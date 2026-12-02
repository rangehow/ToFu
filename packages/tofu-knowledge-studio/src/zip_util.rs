//! Streaming pure-Rust ZIP reader (STORED and DEFLATED, standard + Zip64)
//! using `flate2` and `crc32fast`, with `#![forbid(unsafe_code)]`.
//!
//! Operates over any `Read + Seek` (e.g. `std::fs::File` or `Cursor<&[u8]>`) so
//! 200+ MiB archives inspect their central directory and read individual members
//! with O(CD) memory instead of loading the entire archive into RAM.

use flate2::read::DeflateDecoder;
use std::io::{Cursor, Read, Seek, SeekFrom};

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;

#[derive(Debug, Clone)]
pub struct EocdInfo {
    pub eocd_offset: u64,
    pub disk_number: u16,
    pub cd_start_disk: u16,
    pub disk_entries_u16: u16,
    pub total_entries_u16: u16,
    pub cd_size_u32: u32,
    pub cd_offset_u32: u32,
    pub comment_len: u16,
    pub is_zip64: bool,
    pub total_entries: u64,
    pub cd_size: u64,
    pub cd_offset: u64,
}

#[derive(Debug, Clone)]
pub struct ZipEntryInfo {
    pub name: String,
    pub raw_name: Vec<u8>,
    pub version_made_by: u16,
    pub create_system: u8,
    pub flags: u16,
    pub method: u16,
    pub crc: u32,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub external_attr: u32,
    pub local_offset: u64,
}

impl ZipEntryInfo {
    pub fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }

    pub fn is_encrypted(&self) -> bool {
        (self.flags & 0x0001) != 0
    }

    pub fn unix_mode(&self) -> u32 {
        self.external_attr >> 16
    }
}

pub struct ZipReader<R: Read + Seek> {
    reader: R,
    pub eocd: EocdInfo,
    pub entries: Vec<ZipEntryInfo>,
}

fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let s = data.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let s = data.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_le(data: &[u8], off: usize) -> Option<u64> {
    let s = data.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Inspect EOCD metadata directly from the tail of any `Read + Seek` source.
pub fn inspect_eocd<R: Read + Seek>(reader: &mut R) -> Result<EocdInfo, String> {
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("seek failed: {e}"))?;
    if file_len < 22 {
        return Err("File is not a zip file".into());
    }
    let tail_len = file_len.min(22 + 65535 + 20) as usize;
    let tail_start = file_len - tail_len as u64;
    reader
        .seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("seek failed: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    reader
        .read_exact(&mut tail)
        .map_err(|e| format!("read failed: {e}"))?;

    let mut eocd_rel = None;
    for pos in (0..=tail_len - 22).rev() {
        if read_u32_le(&tail, pos) == Some(EOCD_SIG) {
            let comment_len = read_u16_le(&tail, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == tail_len {
                eocd_rel = Some(pos);
                break;
            }
        }
    }
    let pos = eocd_rel.ok_or_else(|| "File is not a zip file".to_string())?;
    let eocd_offset = tail_start + pos as u64;
    let disk_number = read_u16_le(&tail, pos + 4).ok_or("Truncated EOCD")?;
    let cd_start_disk = read_u16_le(&tail, pos + 6).ok_or("Truncated EOCD")?;
    let disk_entries_u16 = read_u16_le(&tail, pos + 8).ok_or("Truncated EOCD")?;
    let total_entries_u16 = read_u16_le(&tail, pos + 10).ok_or("Truncated EOCD")?;
    let cd_size_u32 = read_u32_le(&tail, pos + 12).ok_or("Truncated EOCD")?;
    let cd_offset_u32 = read_u32_le(&tail, pos + 16).ok_or("Truncated EOCD")?;
    let comment_len = read_u16_le(&tail, pos + 20).ok_or("Truncated EOCD")?;

    let has_zip64_sentinel = disk_number == 0xFFFF
        || cd_start_disk == 0xFFFF
        || disk_entries_u16 == 0xFFFF
        || total_entries_u16 == 0xFFFF
        || cd_size_u32 == 0xFFFF_FFFF
        || cd_offset_u32 == 0xFFFF_FFFF;

    let mut is_zip64 = has_zip64_sentinel;
    let mut total_entries = total_entries_u16 as u64;
    let mut cd_size = cd_size_u32 as u64;
    let mut cd_offset = cd_offset_u32 as u64;

    if eocd_offset >= 20 {
        let mut loc = [0u8; 20];
        if reader.seek(SeekFrom::Start(eocd_offset - 20)).is_ok()
            && reader.read_exact(&mut loc).is_ok()
            && read_u32_le(&loc, 0) == Some(ZIP64_EOCD_LOCATOR_SIG)
        {
            is_zip64 = true;
            if let Some(z64_off) = read_u64_le(&loc, 8) {
                let mut z64 = [0u8; 56];
                if reader.seek(SeekFrom::Start(z64_off)).is_ok()
                    && reader.read_exact(&mut z64).is_ok()
                    && read_u32_le(&z64, 0) == Some(ZIP64_EOCD_SIG)
                {
                    if let Some(v) = read_u64_le(&z64, 32) {
                        total_entries = v;
                    }
                    if let Some(v) = read_u64_le(&z64, 40) {
                        cd_size = v;
                    }
                    if let Some(v) = read_u64_le(&z64, 48) {
                        cd_offset = v;
                    }
                }
            }
        }
    }

    Ok(EocdInfo {
        eocd_offset,
        disk_number,
        cd_start_disk,
        disk_entries_u16,
        total_entries_u16,
        cd_size_u32,
        cd_offset_u32,
        comment_len,
        is_zip64,
        total_entries,
        cd_size,
        cd_offset,
    })
}

impl<R: Read + Seek> ZipReader<R> {
    /// Open a ZIP archive and parse its central directory (with optional caps on
    /// entry count and central-directory size).
    pub fn open(
        mut reader: R,
        max_entries: Option<u64>,
        max_cd_bytes: Option<u64>,
    ) -> Result<Self, String> {
        let eocd = inspect_eocd(&mut reader)?;
        if let Some(limit) = max_entries {
            if eocd.total_entries > limit {
                return Err(format!(
                    "ZIP archive exceeds entry limit ({} > {limit})",
                    eocd.total_entries
                ));
            }
        }
        if let Some(limit) = max_cd_bytes {
            if eocd.cd_size > limit {
                return Err(format!(
                    "ZIP central directory exceeds byte limit ({} > {limit})",
                    eocd.cd_size
                ));
            }
        }
        if eocd.cd_offset.saturating_add(eocd.cd_size) > eocd.eocd_offset {
            return Err("Invalid central directory bounds".into());
        }
        let cd_size_usize =
            usize::try_from(eocd.cd_size).map_err(|_| "Central directory too large".to_string())?;
        reader
            .seek(SeekFrom::Start(eocd.cd_offset))
            .map_err(|e| format!("seek CD failed: {e}"))?;
        let mut cd_buf = vec![0u8; cd_size_usize];
        reader
            .read_exact(&mut cd_buf)
            .map_err(|e| format!("read CD failed: {e}"))?;

        let mut entries = Vec::with_capacity((eocd.total_entries as usize).min(65536));
        let mut cursor = 0usize;
        for _ in 0..eocd.total_entries {
            if cursor + 46 > cd_buf.len() {
                return Err("Truncated central directory".into());
            }
            if read_u32_le(&cd_buf, cursor) != Some(CENTRAL_DIR_HEADER_SIG) {
                return Err("Invalid central directory header signature".into());
            }
            let version_made_by = read_u16_le(&cd_buf, cursor + 4).ok_or("Truncated CD header")?;
            let flags = read_u16_le(&cd_buf, cursor + 8).ok_or("Truncated CD header")?;
            let method = read_u16_le(&cd_buf, cursor + 10).ok_or("Truncated CD header")?;
            let crc = read_u32_le(&cd_buf, cursor + 16).ok_or("Truncated CD header")?;
            let mut comp_size =
                read_u32_le(&cd_buf, cursor + 20).ok_or("Truncated CD header")? as u64;
            let mut uncomp_size =
                read_u32_le(&cd_buf, cursor + 24).ok_or("Truncated CD header")? as u64;
            let name_len = read_u16_le(&cd_buf, cursor + 28).ok_or("Truncated CD header")? as usize;
            let extra_len =
                read_u16_le(&cd_buf, cursor + 30).ok_or("Truncated CD header")? as usize;
            let cmt_len = read_u16_le(&cd_buf, cursor + 32).ok_or("Truncated CD header")? as usize;
            let external_attr = read_u32_le(&cd_buf, cursor + 38).ok_or("Truncated CD header")?;
            let mut local_offset =
                read_u32_le(&cd_buf, cursor + 42).ok_or("Truncated CD header")? as u64;

            let name_start = cursor + 46;
            let name_end = name_start + name_len;
            let extra_end = name_end + extra_len;
            let next_cursor = extra_end + cmt_len;
            if next_cursor > cd_buf.len() {
                return Err("Truncated central directory entry".into());
            }
            let raw_name = cd_buf[name_start..name_end].to_vec();
            let extra = &cd_buf[name_end..extra_end];
            cursor = next_cursor;

            // Parse Zip64 extended information extra field (header ID 0x0001) if needed.
            if uncomp_size == 0xFFFF_FFFF || comp_size == 0xFFFF_FFFF || local_offset == 0xFFFF_FFFF
            {
                let mut ex_pos = 0usize;
                while ex_pos + 4 <= extra.len() {
                    let hid = read_u16_le(extra, ex_pos).unwrap_or(0);
                    let hlen = read_u16_le(extra, ex_pos + 2).unwrap_or(0) as usize;
                    let body_start = ex_pos + 4;
                    let body_end = body_start.saturating_add(hlen).min(extra.len());
                    if hid == 0x0001 {
                        let body = &extra[body_start..body_end];
                        let mut bp = 0usize;
                        if uncomp_size == 0xFFFF_FFFF && bp + 8 <= body.len() {
                            if let Some(v) = read_u64_le(body, bp) {
                                uncomp_size = v;
                            }
                            bp += 8;
                        }
                        if comp_size == 0xFFFF_FFFF && bp + 8 <= body.len() {
                            if let Some(v) = read_u64_le(body, bp) {
                                comp_size = v;
                            }
                            bp += 8;
                        }
                        if local_offset == 0xFFFF_FFFF && bp + 8 <= body.len() {
                            if let Some(v) = read_u64_le(body, bp) {
                                local_offset = v;
                            }
                        }
                        break;
                    }
                    ex_pos = body_end;
                }
            }

            // UTF-8 flag (bit 11) vs CP437/lossy decode
            let name = if (flags & 0x0800) != 0 {
                String::from_utf8_lossy(&raw_name).into_owned()
            } else {
                String::from_utf8(raw_name.clone())
                    .unwrap_or_else(|_| String::from_utf8_lossy(&raw_name).into_owned())
            };

            entries.push(ZipEntryInfo {
                name,
                raw_name,
                version_made_by,
                create_system: (version_made_by >> 8) as u8,
                flags,
                method,
                crc,
                comp_size,
                uncomp_size,
                external_attr,
                local_offset,
            });
        }

        Ok(Self {
            reader,
            eocd,
            entries,
        })
    }

    pub fn find_index(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name == name)
    }

    /// Read and CRC-verify a single member by index, enforcing an optional
    /// uncompressed byte cap while streaming so zip bombs cannot OOM.
    pub fn read_entry_bytes(
        &mut self,
        index: usize,
        max_uncompressed: Option<u64>,
    ) -> Result<Vec<u8>, String> {
        let info = self
            .entries
            .get(index)
            .ok_or_else(|| "ZIP entry index out of bounds".to_string())?
            .clone();
        let mut out = Vec::new();
        self.stream_entry_with_crc(&info, max_uncompressed, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(out)
    }

    /// Stream and CRC-verify a single member into a sink closure (enforcing an
    /// optional uncompressed byte limit on the fly).
    pub fn stream_entry_with_crc<F>(
        &mut self,
        info: &ZipEntryInfo,
        max_uncompressed: Option<u64>,
        mut on_chunk: F,
    ) -> Result<u64, String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if info.is_encrypted() {
            return Err(format!("Encrypted ZIP entry not supported: {}", info.name));
        }
        self.reader
            .seek(SeekFrom::Start(info.local_offset))
            .map_err(|e| format!("seek local header failed: {e}"))?;
        let mut lfh = [0u8; 30];
        self.reader
            .read_exact(&mut lfh)
            .map_err(|e| format!("Truncated local header for {}: {e}", info.name))?;
        if read_u32_le(&lfh, 0) != Some(LOCAL_FILE_HEADER_SIG) {
            return Err(format!("Invalid local header for {}", info.name));
        }
        let l_name_len = read_u16_le(&lfh, 26).ok_or("Truncated local header")? as u64;
        let l_extra_len = read_u16_le(&lfh, 28).ok_or("Truncated local header")? as u64;
        let data_start = info.local_offset + 30 + l_name_len + l_extra_len;
        self.reader
            .seek(SeekFrom::Start(data_start))
            .map_err(|e| format!("seek payload failed: {e}"))?;

        let limited = (&mut self.reader).take(info.comp_size);
        let mut hasher = crc32fast::Hasher::new();
        let mut written: u64 = 0;
        let mut buf = [0u8; 65536];

        match info.method {
            0 => {
                let mut src = limited;
                loop {
                    let n = src
                        .read(&mut buf)
                        .map_err(|e| format!("read error for {}: {e}", info.name))?;
                    if n == 0 {
                        break;
                    }
                    written = written.saturating_add(n as u64);
                    if let Some(cap) = max_uncompressed {
                        if written > cap {
                            return Err(format!(
                                "ZIP entry {} exceeds byte budget ({written} > {cap})",
                                info.name
                            ));
                        }
                    }
                    hasher.update(&buf[..n]);
                    on_chunk(&buf[..n])?;
                }
            }
            8 => {
                let mut dec = DeflateDecoder::new(limited);
                loop {
                    let n = dec
                        .read(&mut buf)
                        .map_err(|e| format!("Deflate decode failed for {}: {e}", info.name))?;
                    if n == 0 {
                        break;
                    }
                    written = written.saturating_add(n as u64);
                    if let Some(cap) = max_uncompressed {
                        if written > cap {
                            return Err(format!(
                                "ZIP entry {} exceeds byte budget ({written} > {cap})",
                                info.name
                            ));
                        }
                    }
                    hasher.update(&buf[..n]);
                    on_chunk(&buf[..n])?;
                }
            }
            other => {
                return Err(format!(
                    "Unsupported ZIP compression method {other} for {}",
                    info.name
                ));
            }
        }

        let actual_crc = hasher.finalize();
        if actual_crc != info.crc {
            return Err(format!("Bad CRC-32 for file '{}'", info.name));
        }
        Ok(written)
    }

    pub fn read_member_by_name(
        &mut self,
        name: &str,
        max_uncompressed: Option<u64>,
    ) -> Result<Option<Vec<u8>>, String> {
        match self.find_index(name) {
            Some(idx) => Ok(Some(self.read_entry_bytes(idx, max_uncompressed)?)),
            None => Ok(None),
        }
    }
}

/// Convenience wrapper for opening a ZIP archive from an in-memory slice.
pub fn open_zip_slice(
    data: &[u8],
    max_entries: Option<u64>,
    max_cd_bytes: Option<u64>,
) -> Result<ZipReader<Cursor<&[u8]>>, String> {
    ZipReader::open(Cursor::new(data), max_entries, max_cd_bytes)
}
