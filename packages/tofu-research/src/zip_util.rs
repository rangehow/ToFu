//! Pure-Rust deterministic ZIP reader and writer (STORED and DEFLATED) using
//! `flate2` and `crc32fast`, with `#![forbid(unsafe_code)]`.

use crate::error::{ResearchError, ResearchResult};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use std::io::{Read, Write};
use tofu_bytes_util::zip::{
    read_u16_le, read_u32_le, CENTRAL_DIR_HEADER_SIG, EOCD_SIG, LOCAL_FILE_HEADER_SIG,
};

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

/// DOS time/date for (1980, 1, 1, 0, 0, 0): time = 0x0000, date = 0x0021.
const DOS_TIME_1980: u16 = 0x0000;
const DOS_DATE_1980: u16 = (1 << 5) | 1; // month=1, day=1, year=0 (1980)

/// Default total uncompressed byte ceiling for `read_zip_bytes`, matching the
/// 64 MiB archive ceiling enforced by `fetch_pinned_archive` in
/// `packages/tofu-core-rs/src/engine/serve/research_document.rs` and
/// `MAX_ARXIV_ARCHIVE_BYTES` in
/// `packages/tofu-core-rs/src/engine/tools/paper_domain.rs` (`tofu-research`
/// cannot import `tofu-core-rs` without a dependency cycle).
pub const MAX_RESEARCH_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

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

struct EocdRecord<'a> {
    eocd_pos: usize,
    total_entries: usize,
    cd_size: usize,
    cd_offset: usize,
    comment: &'a [u8],
}

fn parse_eocd(data: &[u8]) -> Result<EocdRecord<'_>, String> {
    if data.len() < 22 {
        return Err("File is not a zip file".into());
    }
    // Find EOCD signature scanning backwards from end (up to 65557 bytes per PKWARE APPNOTE).
    let min_pos = data.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_pos..=data.len() - 22).rev() {
        if read_u32_le(data, pos) == Some(EOCD_SIG) {
            let comment_len = pos
                .checked_add(20)
                .and_then(|off| read_u16_le(data, off))
                .unwrap_or(0) as usize;
            let expected_end = pos
                .checked_add(22)
                .and_then(|off| off.checked_add(comment_len));
            if expected_end == Some(data.len()) {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "File is not a zip file".to_string())?;
    let total_entries = eocd
        .checked_add(10)
        .and_then(|off| read_u16_le(data, off))
        .ok_or("Truncated EOCD")? as usize;
    let cd_size_u32 = eocd
        .checked_add(12)
        .and_then(|off| read_u32_le(data, off))
        .ok_or("Truncated EOCD")?;
    let cd_size =
        usize::try_from(cd_size_u32).map_err(|_| "ZIP central directory size overflow")?;
    let cd_offset_u32 = eocd
        .checked_add(16)
        .and_then(|off| read_u32_le(data, off))
        .ok_or("Truncated EOCD")?;
    let cd_offset =
        usize::try_from(cd_offset_u32).map_err(|_| "ZIP central directory offset overflow")?;
    let comment_len = eocd
        .checked_add(20)
        .and_then(|off| read_u16_le(data, off))
        .ok_or("Truncated EOCD")? as usize;
    let comment_start = eocd.checked_add(22).ok_or("Truncated ZIP comment")?;
    let comment_end = comment_start
        .checked_add(comment_len)
        .ok_or("Truncated ZIP comment")?;
    let comment = data
        .get(comment_start..comment_end)
        .ok_or("Truncated ZIP comment")?;
    Ok(EocdRecord {
        eocd_pos: eocd,
        total_entries,
        cd_size,
        cd_offset,
        comment,
    })
}

/// Read only the uncompressed EOCD comment from a standard ZIP archive without
/// parsing the central directory or inflating any entry.
pub fn read_zip_comment(data: &[u8]) -> Result<Vec<u8>, String> {
    Ok(parse_eocd(data)?.comment.to_vec())
}

/// Read a standard ZIP archive (STORED or DEFLATED) into comment + ordered entries,
/// bounded by [`MAX_RESEARCH_ARCHIVE_BYTES`] and each entry's declared `uncomp_size`.
pub fn read_zip_bytes(data: &[u8]) -> Result<ParsedZip, String> {
    read_zip_bytes_bounded(data, MAX_RESEARCH_ARCHIVE_BYTES)
}

/// Read a standard ZIP archive (STORED or DEFLATED) into comment + ordered entries,
/// capping cumulative uncompressed output across all entries at `max_bytes` and
/// verifying every entry matches its central-directory declared `uncomp_size`.
pub fn read_zip_bytes_bounded(data: &[u8], max_bytes: usize) -> Result<ParsedZip, String> {
    let eocd = parse_eocd(data)?;
    let comment = eocd.comment.to_vec();
    let cd_end = eocd
        .cd_offset
        .checked_add(eocd.cd_size)
        .ok_or("Invalid central directory bounds")?;
    if cd_end > eocd.eocd_pos {
        return Err("Invalid central directory bounds".into());
    }

    let mut entries = Vec::with_capacity(eocd.total_entries.min(eocd.cd_size / 46));
    let mut total_uncompressed: usize = 0;
    let mut cursor = eocd.cd_offset;
    for _ in 0..eocd.total_entries {
        let name_start = cursor.checked_add(46).ok_or("Truncated CD header")?;
        if name_start > cd_end {
            return Err("Truncated CD header".into());
        }
        if read_u32_le(data, cursor) != Some(CENTRAL_DIR_HEADER_SIG) {
            return Err("Invalid central directory header signature".into());
        }
        let method = read_u16_le(data, cursor + 10).ok_or("Truncated CD header")?;
        let crc = read_u32_le(data, cursor + 16).ok_or("Truncated CD header")?;
        let comp_size =
            usize::try_from(read_u32_le(data, cursor + 20).ok_or("Truncated CD header")?)
                .map_err(|_| "ZIP entry compressed size overflow")?;
        let uncomp_size =
            usize::try_from(read_u32_le(data, cursor + 24).ok_or("Truncated CD header")?)
                .map_err(|_| "ZIP entry uncompressed size overflow")?;
        let name_len = read_u16_le(data, cursor + 28).ok_or("Truncated CD header")? as usize;
        let extra_len = read_u16_le(data, cursor + 30).ok_or("Truncated CD header")? as usize;
        let cmt_len = read_u16_le(data, cursor + 32).ok_or("Truncated CD header")? as usize;
        let local_off =
            usize::try_from(read_u32_le(data, cursor + 42).ok_or("Truncated CD header")?)
                .map_err(|_| "ZIP local header offset overflow")?;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|&end| end <= cd_end)
            .ok_or("Truncated entry name")?;
        let extra_end = name_end
            .checked_add(extra_len)
            .ok_or("Truncated CD header")?;
        let next_cursor = extra_end
            .checked_add(cmt_len)
            .filter(|&end| end <= cd_end)
            .ok_or("Truncated CD header")?;
        let name_bytes = data
            .get(name_start..name_end)
            .ok_or("Truncated entry name")?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        cursor = next_cursor;

        let remaining = max_bytes.saturating_sub(total_uncompressed);
        if uncomp_size > remaining {
            return Err(format!(
                "ZIP entry {name} declared size {uncomp_size} exceeds limit {max_bytes}"
            ));
        }

        if read_u32_le(data, local_off) != Some(LOCAL_FILE_HEADER_SIG) {
            return Err(format!("Invalid local header for {name}"));
        }
        let local_end = local_off
            .checked_add(30)
            .filter(|&end| end <= data.len())
            .ok_or("Truncated local header")?;
        let l_name_len =
            read_u16_le(data, local_off + 26).ok_or("Truncated local header")? as usize;
        let l_extra_len =
            read_u16_le(data, local_off + 28).ok_or("Truncated local header")? as usize;
        let data_start = local_end
            .checked_add(l_name_len)
            .and_then(|off| off.checked_add(l_extra_len))
            .ok_or_else(|| format!("ZIP offset overflow for {name}"))?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| format!("Truncated payload for {name}"))?;
        let raw_slice = data
            .get(data_start..data_end)
            .ok_or_else(|| format!("Truncated payload for {name}"))?;

        let content = match method {
            0 => {
                if raw_slice.len() != uncomp_size {
                    return Err(format!(
                        "ZIP entry {name} size {} does not match declared size {uncomp_size}",
                        raw_slice.len()
                    ));
                }
                raw_slice.to_vec()
            }
            8 => {
                let limit = uncomp_size.min(remaining);
                let mut dec = DeflateDecoder::new(raw_slice).take((limit as u64).saturating_add(1));
                let mut out = Vec::with_capacity(limit.min(raw_slice.len()));
                dec.read_to_end(&mut out)
                    .map_err(|e| format!("Deflate decode failed for {name}: {e}"))?;
                if out.len() > limit {
                    return Err(format!(
                        "ZIP entry {name} inflated output exceeds limit {limit} (declared {uncomp_size})"
                    ));
                }
                if out.len() != uncomp_size {
                    return Err(format!(
                        "ZIP entry {name} inflated size {} does not match declared size {uncomp_size}",
                        out.len()
                    ));
                }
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
        total_uncompressed = total_uncompressed
            .checked_add(content.len())
            .ok_or("ZIP uncompressed size overflow")?;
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

    fn build_single_raw_zip(
        name: &str,
        method: u16,
        crc: u32,
        comp_size: u32,
        uncomp_size: u32,
        payload: &[u8],
        comment: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&DOS_TIME_1980.to_le_bytes());
        out.extend_from_slice(&DOS_DATE_1980.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(payload);

        let cd_offset = out.len() as u32;
        out.extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&DOS_TIME_1980.to_le_bytes());
        out.extend_from_slice(&DOS_DATE_1980.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(0o644u32 << 16).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        let cd_size = out.len() as u32 - cd_offset;

        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    fn deflate_zeros(total_len: usize) -> (Vec<u8>, u32) {
        let chunk = [0u8; 65_536];
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
        let mut hasher = crc32fast::Hasher::new();
        let mut remaining = total_len;
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            enc.write_all(&chunk[..take]).unwrap();
            hasher.update(&chunk[..take]);
            remaining -= take;
        }
        (enc.finish().unwrap(), hasher.finalize())
    }

    #[test]
    fn test_read_zip_rejects_forged_and_oversized_deflate() {
        let bomb_size = 100 * 1024 * 1024usize;
        let (compressed, crc) = deflate_zeros(bomb_size);

        // Forged small uncomp_size rejected even when caller cap is 64 MiB.
        let forged = build_single_raw_zip(
            "bomb.bin",
            8,
            crc,
            compressed.len() as u32,
            16,
            &compressed,
            b"comment-ok",
        );
        let err = read_zip_bytes_bounded(&forged, MAX_RESEARCH_ARCHIVE_BYTES)
            .map(|p| p.entries.len())
            .expect_err("forged uncomp_size must be rejected");
        assert!(
            err.contains("declared") && err.contains("exceeds"),
            "unexpected error: {err}"
        );
        assert!(read_zip_bytes(&forged).is_err());

        // Honest large uncomp_size exceeding caller cap rejected without allocating bomb.
        let honest = build_single_raw_zip(
            "bomb.bin",
            8,
            crc,
            compressed.len() as u32,
            bomb_size as u32,
            &compressed,
            b"",
        );
        let cap_err = read_zip_bytes_bounded(&honest, 1024)
            .map(|p| p.entries.len())
            .expect_err("oversized entry must be rejected");
        assert!(
            cap_err.contains("exceeds limit 1024"),
            "unexpected: {cap_err}"
        );

        // Over-declared uncomp_size (inflated output shorter than declared) rejected.
        let (small_comp, small_crc) = deflate_zeros(16);
        let over_declared = build_single_raw_zip(
            "short.bin",
            8,
            small_crc,
            small_comp.len() as u32,
            64,
            &small_comp,
            b"",
        );
        let short_err = read_zip_bytes_bounded(&over_declared, 1024)
            .map(|p| p.entries.len())
            .expect_err("over-declared uncomp_size must be rejected");
        assert!(
            short_err.contains("does not match declared size 64"),
            "{short_err}"
        );

        // Exact boundary and empty deflated entry succeed.
        let exact = build_single_raw_zip(
            "exact.bin",
            8,
            small_crc,
            small_comp.len() as u32,
            16,
            &small_comp,
            b"",
        );
        assert_eq!(
            read_zip_bytes_bounded(&exact, 16).unwrap().entries[0]
                .1
                .len(),
            16
        );

        let (empty_comp, empty_crc) = deflate_zeros(0);
        let empty = build_single_raw_zip(
            "empty.bin",
            8,
            empty_crc,
            empty_comp.len() as u32,
            0,
            &empty_comp,
            b"",
        );
        assert_eq!(
            read_zip_bytes_bounded(&empty, 0).unwrap().entries[0]
                .1
                .len(),
            0
        );

        // Cumulative cap across multiple entries enforced.
        let two = build_deterministic_zip(&[
            ZipEntryOut {
                name: "a.bin".into(),
                data: vec![1u8; 600],
                compress_deflate: true,
                create_system: 3,
                external_attr: 0o600 << 16,
            },
            ZipEntryOut {
                name: "b.bin".into(),
                data: vec![2u8; 600],
                compress_deflate: true,
                create_system: 3,
                external_attr: 0o600 << 16,
            },
        ])
        .unwrap();
        assert!(read_zip_bytes_bounded(&two, 1000).is_err());
        assert_eq!(read_zip_bytes_bounded(&two, 1200).unwrap().entries.len(), 2);

        // read_zip_comment reads only uncompressed EOCD comment (ignores corrupt payload).
        let corrupt = build_single_raw_zip("bad.bin", 8, 0, 4, 10, &[0xFF; 4], b"abc123\n");
        assert_eq!(read_zip_comment(&corrupt).unwrap(), b"abc123\n");
        assert!(read_zip_comment(b"not-a-zip").is_err());
    }
}
