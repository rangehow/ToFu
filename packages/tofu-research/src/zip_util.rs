//! Pure-Rust deterministic ZIP reader and writer (STORED and DEFLATED) using
//! `flate2` and `crc32fast`, with `#![forbid(unsafe_code)]`.

use crate::error::{ResearchError, ResearchResult};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use std::io::{Read, Write};

#[derive(Debug, Clone)]
pub struct ZipEntryOut {
    pub name: String,
    pub data: Vec<u8>,
    pub compress_deflate: bool,
    pub create_system: u8,
    pub external_attr: u32,
}

#[derive(Debug, Clone)]
pub struct ParsedZip {
    pub comment: Vec<u8>,
    pub entries: Vec<(String, Vec<u8>)>,
}

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;

/// DOS time/date for (1980, 1, 1, 0, 0, 0): time = 0x0000, date = 0x0021.
const DOS_TIME_1980: u16 = 0x0000;
const DOS_DATE_1980: u16 = (1 << 5) | 1; // month=1, day=1, year=0 (1980)

/// Build a deterministic ZIP archive matching Python `zipfile.ZipFile` conventions
/// (1980-01-01 00:00:00 timestamp, explicit external_attr and create_system).
pub fn build_deterministic_zip(entries: &[ZipEntryOut]) -> ResearchResult<Vec<u8>> {
    let mut out = Vec::new();
    struct CentralMeta {
        name_bytes: Vec<u8>,
        method: u16,
        flags: u16,
        crc: u32,
        comp_size: u32,
        uncomp_size: u32,
        local_offset: u32,
        create_system: u8,
        external_attr: u32,
    }
    let mut central = Vec::with_capacity(entries.len());

    for entry in entries {
        let name_bytes = entry.name.as_bytes().to_vec();
        let is_ascii = name_bytes.iter().all(|&b| b < 0x80);
        let flags: u16 = if is_ascii { 0 } else { 0x0800 }; // UTF-8 flag matches Python zipfile
        let crc = crc32fast::hash(&entry.data);
        let uncomp_size = u32::try_from(entry.data.len())
            .map_err(|_| ResearchError::value_error("ZIP entry too large"))?;
        let (method, compressed) = if entry.compress_deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&entry.data)
                .map_err(|e| ResearchError::runtime_error(format!("deflate error: {e}")))?;
            let buf = enc
                .finish()
                .map_err(|e| ResearchError::runtime_error(format!("deflate finish error: {e}")))?;
            (8u16, buf)
        } else {
            (0u16, entry.data.clone())
        };
        let comp_size = u32::try_from(compressed.len())
            .map_err(|_| ResearchError::value_error("ZIP compressed entry too large"))?;
        let local_offset = u32::try_from(out.len())
            .map_err(|_| ResearchError::value_error("ZIP offset overflow"))?;

        // Local file header (30 bytes + name)
        out.extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed to extract (2.0)
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&DOS_TIME_1980.to_le_bytes());
        out.extend_from_slice(&DOS_DATE_1980.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&name_bytes);
        out.extend_from_slice(&compressed);

        central.push(CentralMeta {
            name_bytes,
            method,
            flags,
            crc,
            comp_size,
            uncomp_size,
            local_offset,
            create_system: entry.create_system,
            external_attr: entry.external_attr,
        });
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| ResearchError::value_error("ZIP central directory offset overflow"))?;

    for meta in &central {
        out.extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
        let version_made_by: u16 = ((meta.create_system as u16) << 8) | 20u16;
        out.extend_from_slice(&version_made_by.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&meta.flags.to_le_bytes());
        out.extend_from_slice(&meta.method.to_le_bytes());
        out.extend_from_slice(&DOS_TIME_1980.to_le_bytes());
        out.extend_from_slice(&DOS_DATE_1980.to_le_bytes());
        out.extend_from_slice(&meta.crc.to_le_bytes());
        out.extend_from_slice(&meta.comp_size.to_le_bytes());
        out.extend_from_slice(&meta.uncomp_size.to_le_bytes());
        out.extend_from_slice(&(meta.name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&meta.external_attr.to_le_bytes());
        out.extend_from_slice(&meta.local_offset.to_le_bytes());
        out.extend_from_slice(&meta.name_bytes);
    }

    let cd_size = u32::try_from(out.len() - (cd_offset as usize))
        .map_err(|_| ResearchError::value_error("ZIP central directory size overflow"))?;
    let count = u16::try_from(central.len())
        .map_err(|_| ResearchError::value_error("Too many ZIP entries"))?;

    // End of central directory record (22 bytes)
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let slice = data.get(off..off + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let slice = data.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Read a standard ZIP archive (STORED or DEFLATED) into comment + ordered entries.
pub fn read_zip_bytes(data: &[u8]) -> Result<ParsedZip, String> {
    if data.len() < 22 {
        return Err("File is not a zip file".into());
    }
    // Find EOCD signature scanning backwards from end (up to 65557 bytes).
    let min_pos = data.len().saturating_sub(22 + 65535);
    let mut eocd_pos = None;
    for pos in (min_pos..=data.len() - 22).rev() {
        if read_u32_le(data, pos) == Some(EOCD_SIG) {
            let comment_len = read_u16_le(data, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == data.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "File is not a zip file".to_string())?;
    let total_entries = read_u16_le(data, eocd + 10).ok_or("Truncated EOCD")? as usize;
    let cd_size = read_u32_le(data, eocd + 12).ok_or("Truncated EOCD")? as usize;
    let cd_offset = read_u32_le(data, eocd + 16).ok_or("Truncated EOCD")? as usize;
    let comment_len = read_u16_le(data, eocd + 20).ok_or("Truncated EOCD")? as usize;
    let comment = data
        .get(eocd + 22..eocd + 22 + comment_len)
        .ok_or("Truncated ZIP comment")?
        .to_vec();

    if cd_offset + cd_size > eocd {
        return Err("Invalid central directory bounds".into());
    }

    let mut entries = Vec::with_capacity(total_entries);
    let mut cursor = cd_offset;
    for _ in 0..total_entries {
        if read_u32_le(data, cursor) != Some(CENTRAL_DIR_HEADER_SIG) {
            return Err("Invalid central directory header signature".into());
        }
        let method = read_u16_le(data, cursor + 10).ok_or("Truncated CD header")?;
        let crc = read_u32_le(data, cursor + 16).ok_or("Truncated CD header")?;
        let comp_size = read_u32_le(data, cursor + 20).ok_or("Truncated CD header")? as usize;
        let name_len = read_u16_le(data, cursor + 28).ok_or("Truncated CD header")? as usize;
        let extra_len = read_u16_le(data, cursor + 30).ok_or("Truncated CD header")? as usize;
        let cmt_len = read_u16_le(data, cursor + 32).ok_or("Truncated CD header")? as usize;
        let local_off = read_u32_le(data, cursor + 42).ok_or("Truncated CD header")? as usize;
        let name_bytes = data
            .get(cursor + 46..cursor + 46 + name_len)
            .ok_or("Truncated entry name")?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        cursor += 46 + name_len + extra_len + cmt_len;

        if read_u32_le(data, local_off) != Some(LOCAL_FILE_HEADER_SIG) {
            return Err(format!("Invalid local header for {name}"));
        }
        let l_name_len =
            read_u16_le(data, local_off + 26).ok_or("Truncated local header")? as usize;
        let l_extra_len =
            read_u16_le(data, local_off + 28).ok_or("Truncated local header")? as usize;
        let data_start = local_off + 30 + l_name_len + l_extra_len;
        let raw_slice = data
            .get(data_start..data_start + comp_size)
            .ok_or_else(|| format!("Truncated payload for {name}"))?;

        let content = match method {
            0 => raw_slice.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(raw_slice);
                let mut out = Vec::new();
                dec.read_to_end(&mut out)
                    .map_err(|e| format!("Deflate decode failed for {name}: {e}"))?;
                out
            }
            other => {
                return Err(format!(
                    "Unsupported ZIP compression method {other} for {name}"
                ))
            }
        };
        if crc32fast::hash(&content) != crc {
            return Err(format!("CRC-32 mismatch for {name}"));
        }
        entries.push((name, content));
    }

    Ok(ParsedZip { comment, entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zip_roundtrip_stored_and_deflated() {
        let entries = vec![
            ZipEntryOut {
                name: "a.txt".into(),
                data: b"hello world".to_vec(),
                compress_deflate: false,
                create_system: 3,
                external_attr: 0o600 << 16,
            },
            ZipEntryOut {
                name: "sub/b.tex".into(),
                data: b"\\section{Test}\nSome repeated text text text.".to_vec(),
                compress_deflate: true,
                create_system: 3,
                external_attr: 0o600 << 16,
            },
        ];
        let bytes = build_deterministic_zip(&entries).unwrap();
        let parsed = read_zip_bytes(&bytes).unwrap();
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].0, "a.txt");
        assert_eq!(parsed.entries[0].1, b"hello world");
        assert_eq!(parsed.entries[1].0, "sub/b.tex");
        assert_eq!(
            parsed.entries[1].1,
            b"\\section{Test}\nSome repeated text text text."
        );
    }
}
