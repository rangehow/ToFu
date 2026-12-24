//! Pure safe-Rust RFC 7578 `multipart/form-data` parser and ZIP archive reader
//! (`unsafe_code = "forbid"`, zero new Cargo crates).

use crate::routes::deflate::{crc32_ieee, inflate_raw};
use http::header::CONTENT_TYPE;
use http::HeaderMap;

/// One parsed part from a `multipart/form-data` request body.
#[derive(Clone, Debug)]
pub(crate) struct MultipartPart {
    pub(crate) name: String,
    pub(crate) filename: Option<String>,
    pub(crate) data: Vec<u8>,
}

/// Extract the `boundary` parameter from a `multipart/*` Content-Type header.
pub(crate) fn multipart_boundary(headers: &HeaderMap) -> Option<String> {
    let ct = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let trimmed = ct.trim();
    if !trimmed
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("multipart/"))
    {
        return None;
    }
    for param in trimmed.split(';').skip(1) {
        let p = param.trim();
        if let Some((k, v)) = p.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let mut val = v.trim();
                if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    val = &val[1..val.len() - 1];
                }
                if !val.is_empty() && val.len() <= 200 {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start + needle.len() > haystack.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| start + pos)
}

fn parse_disposition(header_val: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut filename = None;
    for segment in header_val.split(';').skip(1) {
        let seg = segment.trim();
        let Some((k, raw_v)) = seg.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let mut val = raw_v.trim().to_owned();
        if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            val = val[1..val.len() - 1]
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
        }
        if key == "name" {
            name = Some(val);
        } else if key == "filename" {
            filename = Some(val);
        } else if key == "filename*" && filename.is_none() {
            // RFC 5987: charset''percent-encoded
            if let Some((_, encoded)) = val.rsplit_once("''") {
                if let Ok(decoded) = url::form_urlencoded::parse(format!("f={encoded}").as_bytes())
                    .next()
                    .map(|(_, v)| v.into_owned())
                    .ok_or(())
                {
                    filename = Some(decoded);
                }
            }
        }
    }
    (name, filename)
}

/// Parse a `multipart/form-data` request body into its constituent parts.
pub(crate) fn parse_multipart(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Vec<MultipartPart>, String> {
    let boundary = multipart_boundary(headers)
        .ok_or_else(|| "Request must be multipart/form-data".to_owned())?;
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = match find_bytes(body, &delim, 0) {
        Some(idx) => idx + delim.len(),
        None => return Ok(parts),
    };
    loop {
        if pos + 2 <= body.len() && &body[pos..pos + 2] == b"--" {
            break;
        }
        if pos + 2 <= body.len() && &body[pos..pos + 2] == b"\r\n" {
            pos += 2;
        } else if pos < body.len() && body[pos] == b'\n' {
            pos += 1;
        } else {
            break;
        }
        let header_end = if let Some(idx) = find_bytes(body, b"\r\n\r\n", pos) {
            (idx, idx + 4)
        } else if let Some(idx) = find_bytes(body, b"\n\n", pos) {
            (idx, idx + 2)
        } else {
            break;
        };
        let header_str = String::from_utf8_lossy(&body[pos..header_end.0]);
        let mut name = None;
        let mut filename = None;
        for line in header_str.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    let (n, f) = parse_disposition(v.trim());
                    name = n;
                    filename = f;
                }
            }
        }
        let data_start = header_end.1;
        let next_delim = match find_bytes(body, &delim, data_start) {
            Some(idx) => idx,
            None => break,
        };
        let mut data_end = next_delim;
        if data_end >= data_start + 2 && &body[data_end - 2..data_end] == b"\r\n" {
            data_end -= 2;
        } else if data_end > data_start && body[data_end - 1] == b'\n' {
            data_end -= 1;
        }
        if let Some(field_name) = name {
            parts.push(MultipartPart {
                name: field_name,
                filename,
                data: body[data_start..data_end].to_vec(),
            });
        }
        pos = next_delim + delim.len();
    }
    Ok(parts)
}

/// One validated ZIP Central Directory entry.
#[derive(Clone, Debug)]
pub(crate) struct ZipEntry {
    pub(crate) filename: String,
    pub(crate) is_dir: bool,
    pub(crate) posix_mode: u16,
    pub(crate) flag_bits: u16,
    pub(crate) method: u16,
    pub(crate) crc32: u32,
    pub(crate) compressed_size: usize,
    pub(crate) uncompressed_size: usize,
    pub(crate) local_header_offset: usize,
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let b = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let b = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Validate EOCD and parse all Central Directory entries of a non-Zip64 ZIP archive.
pub(crate) fn parse_zip_directory(
    bytes: &[u8],
    max_entries: usize,
    max_cd_bytes: usize,
) -> Result<Vec<ZipEntry>, String> {
    let size = bytes.len();
    if size < 22 {
        return Err("Zip archive has no valid end directory record".to_owned());
    }
    let tail_start = size.saturating_sub(65_557);
    let tail = &bytes[tail_start..];
    let mut eocd_rel = None;
    let mut search = tail.len().saturating_sub(22);
    loop {
        if tail.get(search..search + 4) == Some(b"PK\x05\x06") {
            let comment_len = usize::from(read_u16_le(tail, search + 20).unwrap_or(u16::MAX));
            if search + 22 + comment_len == tail.len() {
                eocd_rel = Some(search);
                break;
            }
        }
        if search == 0 {
            break;
        }
        search -= 1;
    }
    let pos = eocd_rel.ok_or_else(|| "Zip archive has no valid end directory record".to_owned())?;
    let disk_number = read_u16_le(tail, pos + 4).unwrap_or(0);
    let directory_disk = read_u16_le(tail, pos + 6).unwrap_or(0);
    let disk_entries = read_u16_le(tail, pos + 8).unwrap_or(0);
    let total_entries = read_u16_le(tail, pos + 10).unwrap_or(0);
    let directory_bytes = read_u32_le(tail, pos + 12).unwrap_or(0);
    let directory_offset = read_u32_le(tail, pos + 16).unwrap_or(0);

    if disk_number != 0 || directory_disk != 0 || disk_entries != total_entries {
        return Err("Multi-disk zip archives are not supported".to_owned());
    }
    if total_entries == 0xFFFF || directory_bytes == 0xFFFF_FFFF || directory_offset == 0xFFFF_FFFF
    {
        return Err("Zip64 archives are not supported".to_owned());
    }
    if usize::from(total_entries) > max_entries {
        return Err(format!("Archive exceeds {max_entries} directory entries"));
    }
    if u64::from(directory_bytes) > u64::try_from(max_cd_bytes).unwrap_or(u64::MAX) {
        return Err(format!(
            "Archive central directory exceeds {max_cd_bytes} bytes"
        ));
    }
    let cd_start = directory_offset as usize;
    let cd_end = cd_start
        .checked_add(directory_bytes as usize)
        .ok_or_else(|| "Zip central directory points outside the archive".to_owned())?;
    if cd_end > size {
        return Err("Zip central directory points outside the archive".to_owned());
    }

    let mut entries = Vec::with_capacity(usize::from(total_entries));
    let mut cursor = cd_start;
    for _ in 0..total_entries {
        if cursor + 46 > cd_end || bytes.get(cursor..cursor + 4) != Some(b"PK\x01\x02") {
            return Err("Invalid zip archive: corrupt central directory entry".to_owned());
        }
        let flag_bits = read_u16_le(bytes, cursor + 8).unwrap_or(0);
        let method = read_u16_le(bytes, cursor + 10).unwrap_or(0);
        let crc32 = read_u32_le(bytes, cursor + 16).unwrap_or(0);
        let compressed_size = read_u32_le(bytes, cursor + 20).unwrap_or(0) as usize;
        let uncompressed_size = read_u32_le(bytes, cursor + 24).unwrap_or(0) as usize;
        let name_len = usize::from(read_u16_le(bytes, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16_le(bytes, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16_le(bytes, cursor + 32).unwrap_or(0));
        let ext_attr = read_u32_le(bytes, cursor + 38).unwrap_or(0);
        let local_header_offset = read_u32_le(bytes, cursor + 42).unwrap_or(0) as usize;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let next = name_end + extra_len + comment_len;
        if next > cd_end {
            return Err("Invalid zip archive: truncated central directory entry".to_owned());
        }
        let filename = String::from_utf8(bytes[name_start..name_end].to_vec())
            .unwrap_or_else(|_| String::from_utf8_lossy(&bytes[name_start..name_end]).into_owned());
        let posix_mode = ((ext_attr >> 16) & 0xFFFF) as u16;
        let is_dir = filename.ends_with('/');
        entries.push(ZipEntry {
            filename,
            is_dir,
            posix_mode,
            flag_bits,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        cursor = next;
    }
    Ok(entries)
}

/// Extract one validated regular-file entry from a ZIP byte slice.
pub(crate) fn extract_zip_entry(
    bytes: &[u8],
    entry: &ZipEntry,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if entry.uncompressed_size > max_bytes {
        return Err("Archive entry expanded beyond its declared size".to_owned());
    }
    let off = entry.local_header_offset;
    if off + 30 > bytes.len() || bytes.get(off..off + 4) != Some(b"PK\x03\x04") {
        return Err("Invalid zip archive: missing local file header".to_owned());
    }
    let fname_len = usize::from(read_u16_le(bytes, off + 26).unwrap_or(0));
    let extra_len = usize::from(read_u16_le(bytes, off + 28).unwrap_or(0));
    let data_start = off + 30 + fname_len + extra_len;
    let data_end = data_start
        .checked_add(entry.compressed_size)
        .ok_or_else(|| "Invalid zip archive: entry data overflow".to_owned())?;
    if data_end > bytes.len() {
        return Err("Invalid zip archive: truncated file data".to_owned());
    }
    let raw = &bytes[data_start..data_end];
    let limit = entry.uncompressed_size.min(max_bytes);
    let out = match entry.method {
        0 => {
            if raw.len() != entry.uncompressed_size {
                return Err("Archive entry size did not match its declaration".to_owned());
            }
            raw.to_vec()
        }
        8 => inflate_raw(raw, limit).map_err(|e| {
            if e.contains("limit exceeded") {
                "Archive entry expanded beyond its declared size".to_owned()
            } else {
                format!("Invalid zip archive: {e}")
            }
        })?,
        other => {
            return Err(format!(
                "Invalid zip archive: unsupported compression method {other}"
            ));
        }
    };
    if out.len() != entry.uncompressed_size {
        return Err("Archive entry size did not match its declaration".to_owned());
    }
    if crc32_ieee(&out) != entry.crc32 {
        return Err("Invalid zip archive: CRC-32 mismatch".to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_eocd(total_entries: u16, cd_bytes: u32, cd_offset: u32) -> [u8; 22] {
        let mut eocd = [0u8; 22];
        eocd[..4].copy_from_slice(b"PK\x05\x06");
        eocd[8..10].copy_from_slice(&total_entries.to_le_bytes());
        eocd[10..12].copy_from_slice(&total_entries.to_le_bytes());
        eocd[12..16].copy_from_slice(&cd_bytes.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
        eocd
    }

    #[test]
    fn parse_zip_directory_reports_dynamic_cd_limit_and_generic_zip64_error() {
        let zip64 = minimal_eocd(0xFFFF, 0, 0);
        let err = parse_zip_directory(&zip64, 16, 1024).unwrap_err();
        assert_eq!(err, "Zip64 archives are not supported");

        let large_cd = minimal_eocd(1, 512, 0);
        let err = parse_zip_directory(&large_cd, 16, 128).unwrap_err();
        assert!(err.contains("128"), "unexpected error: {err}");
        assert!(!err.contains("16 MiB"), "hardcoded limit leaked: {err}");
    }
}
