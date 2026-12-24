//! Streaming pure-Rust ZIP reader (STORED and DEFLATED, standard + Zip64)
//! using `flate2` and `crc32fast`, with `#![forbid(unsafe_code)]`.
//!
//! Operates over any `Read + Seek` (e.g. `std::fs::File` or `Cursor<&[u8]>`) so
//! 200+ MiB archives inspect their central directory and read individual members
//! with O(CD) memory instead of loading the entire archive into RAM.

use flate2::read::DeflateDecoder;
use std::io::{Cursor, Read, Seek, SeekFrom};
use tofu_bytes_util::zip::{
    read_u16_le, read_u32_le, read_u64_le, CENTRAL_DIR_HEADER_SIG, EOCD_SIG, LOCAL_FILE_HEADER_SIG,
    ZIP64_EOCD_LOCATOR_SIG, ZIP64_EOCD_SIG,
};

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

#[cfg(test)]
pub(crate) mod test_zip {
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;
    use tofu_bytes_util::zip::{
        CENTRAL_DIR_HEADER_SIG, EOCD_SIG, LOCAL_FILE_HEADER_SIG, ZIP64_EOCD_LOCATOR_SIG,
        ZIP64_EOCD_SIG,
    };

    #[derive(Clone)]
    pub(crate) struct SpecEntry<'a> {
        pub name: &'a [u8],
        pub payload: &'a [u8],
        pub method: u16,
        pub flags: u16,
        pub external_attr: u32,
        pub version_made_by: u16,
        pub override_crc: Option<u32>,
        pub override_uncomp_size: Option<u64>,
        pub override_comp_payload: Option<Vec<u8>>,
        pub use_zip64_extra: bool,
    }

    impl<'a> SpecEntry<'a> {
        pub fn stored(name: &'a str, payload: &'a [u8]) -> Self {
            Self {
                name: name.as_bytes(),
                payload,
                method: 0,
                flags: 0x0800,
                external_attr: 0o100644 << 16,
                version_made_by: (3 << 8) | 20,
                override_crc: None,
                override_uncomp_size: None,
                override_comp_payload: None,
                use_zip64_extra: false,
            }
        }

        pub fn deflated(name: &'a str, payload: &'a [u8]) -> Self {
            Self {
                method: 8,
                ..Self::stored(name, payload)
            }
        }

        pub fn dir(name: &'a str) -> Self {
            Self {
                external_attr: 0o040755 << 16,
                ..Self::stored(name, b"")
            }
        }
    }

    pub(crate) struct ZipBuildOptions<'a> {
        pub comment: &'a [u8],
        pub zip64_eocd: bool,
        pub disk_number: u16,
        pub cd_start_disk: u16,
        pub override_disk_entries: Option<u16>,
        pub override_total_entries: Option<u16>,
        pub override_cd_size: Option<u32>,
        pub override_cd_offset: Option<u32>,
    }

    impl Default for ZipBuildOptions<'_> {
        fn default() -> Self {
            Self {
                comment: b"",
                zip64_eocd: false,
                disk_number: 0,
                cd_start_disk: 0,
                override_disk_entries: None,
                override_total_entries: None,
                override_cd_size: None,
                override_cd_offset: None,
            }
        }
    }

    pub(crate) fn build_zip(entries: &[SpecEntry<'_>]) -> Vec<u8> {
        build_zip_with_options(entries, &ZipBuildOptions::default())
    }

    pub(crate) fn build_zip_with_options(
        entries: &[SpecEntry<'_>],
        opts: &ZipBuildOptions<'_>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for entry in entries {
            let local_offset = out.len() as u64;
            let comp_bytes = if let Some(ref raw) = entry.override_comp_payload {
                raw.clone()
            } else if entry.method == 8 {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(entry.payload).expect("deflate write");
                enc.finish().expect("deflate finish")
            } else {
                entry.payload.to_vec()
            };
            let crc = entry.override_crc.unwrap_or_else(|| {
                let mut h = crc32fast::Hasher::new();
                h.update(entry.payload);
                h.finalize()
            });
            let comp_size = comp_bytes.len() as u64;
            let uncomp_size = entry
                .override_uncomp_size
                .unwrap_or(entry.payload.len() as u64);

            // Local file header
            out.extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&entry.flags.to_le_bytes());
            out.extend_from_slice(&entry.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp_size.min(0xFFFF_FFFF) as u32).to_le_bytes());
            out.extend_from_slice(&(uncomp_size.min(0xFFFF_FFFF) as u32).to_le_bytes());
            out.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(entry.name);
            out.extend_from_slice(&comp_bytes);

            // Central directory header
            let mut extra = Vec::new();
            let (cd_comp_u32, cd_uncomp_u32, cd_off_u32) = if entry.use_zip64_extra {
                extra.extend_from_slice(&0x0001u16.to_le_bytes());
                extra.extend_from_slice(&24u16.to_le_bytes());
                extra.extend_from_slice(&uncomp_size.to_le_bytes());
                extra.extend_from_slice(&comp_size.to_le_bytes());
                extra.extend_from_slice(&local_offset.to_le_bytes());
                (0xFFFF_FFFFu32, 0xFFFF_FFFFu32, 0xFFFF_FFFFu32)
            } else {
                (comp_size as u32, uncomp_size as u32, local_offset as u32)
            };

            cd.extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
            cd.extend_from_slice(&entry.version_made_by.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
            cd.extend_from_slice(&entry.flags.to_le_bytes());
            cd.extend_from_slice(&entry.method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&cd_comp_u32.to_le_bytes());
            cd.extend_from_slice(&cd_uncomp_u32.to_le_bytes());
            cd.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            cd.extend_from_slice(&entry.external_attr.to_le_bytes());
            cd.extend_from_slice(&cd_off_u32.to_le_bytes());
            cd.extend_from_slice(entry.name);
            cd.extend_from_slice(&extra);
        }

        let cd_offset = out.len() as u64;
        let cd_size = cd.len() as u64;
        out.extend_from_slice(&cd);

        let total_entries = entries.len() as u64;
        if opts.zip64_eocd {
            let z64_eocd_offset = out.len() as u64;
            // ZIP64 EOCD record (56 bytes)
            out.extend_from_slice(&ZIP64_EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&44u64.to_le_bytes()); // size of remaining record
            out.extend_from_slice(&45u16.to_le_bytes()); // version made by
            out.extend_from_slice(&45u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u32.to_le_bytes()); // disk number
            out.extend_from_slice(&0u32.to_le_bytes()); // cd start disk
            out.extend_from_slice(&total_entries.to_le_bytes());
            out.extend_from_slice(&total_entries.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());

            // ZIP64 EOCD locator (20 bytes)
            out.extend_from_slice(&ZIP64_EOCD_LOCATOR_SIG.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&z64_eocd_offset.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
        }

        let eocd_entries_u16 = opts.override_total_entries.unwrap_or(if opts.zip64_eocd {
            0xFFFF
        } else {
            entries.len() as u16
        });
        let eocd_disk_entries_u16 = opts.override_disk_entries.unwrap_or(eocd_entries_u16);
        let eocd_cd_size_u32 = opts.override_cd_size.unwrap_or(if opts.zip64_eocd {
            0xFFFF_FFFF
        } else {
            cd_size as u32
        });
        let eocd_cd_off_u32 = opts.override_cd_offset.unwrap_or(if opts.zip64_eocd {
            0xFFFF_FFFF
        } else {
            cd_offset as u32
        });

        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&opts.disk_number.to_le_bytes());
        out.extend_from_slice(&opts.cd_start_disk.to_le_bytes());
        out.extend_from_slice(&eocd_disk_entries_u16.to_le_bytes());
        out.extend_from_slice(&eocd_entries_u16.to_le_bytes());
        out.extend_from_slice(&eocd_cd_size_u32.to_le_bytes());
        out.extend_from_slice(&eocd_cd_off_u32.to_le_bytes());
        out.extend_from_slice(&(opts.comment.len() as u16).to_le_bytes());
        out.extend_from_slice(opts.comment);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_zip::{build_zip, build_zip_with_options, SpecEntry, ZipBuildOptions};
    use super::*;

    #[test]
    fn valid_multi_entry_stored_and_deflated_archive_with_comment() {
        let data = build_zip_with_options(
            &[
                SpecEntry::dir("docs/"),
                SpecEntry::stored("docs/readme.txt", b"hello stored"),
                SpecEntry::deflated(
                    "docs/nested/report.txt",
                    b"alpha beta gamma ".repeat(64).as_slice(),
                ),
            ],
            &ZipBuildOptions {
                comment: b"archive-comment-v1",
                ..Default::default()
            },
        );
        let mut reader = open_zip_slice(&data, Some(10), Some(4096)).expect("open valid zip");
        assert!(!reader.eocd.is_zip64);
        assert_eq!(reader.eocd.total_entries, 3);
        assert_eq!(reader.eocd.comment_len, 18);
        assert_eq!(reader.entries.len(), 3);
        assert!(reader.entries[0].is_dir());
        assert_eq!(reader.entries[0].unix_mode(), 0o040755);
        assert_eq!(reader.entries[0].create_system, 3);
        assert!(!reader.entries[1].is_dir());
        assert!(!reader.entries[1].is_encrypted());
        assert_eq!(reader.find_index("docs/readme.txt"), Some(1));
        assert_eq!(reader.find_index("missing.txt"), None);
        assert_eq!(
            reader
                .read_member_by_name("docs/readme.txt", Some(64))
                .unwrap(),
            Some(b"hello stored".to_vec())
        );
        assert_eq!(
            reader
                .read_member_by_name("docs/nested/report.txt", Some(4096))
                .unwrap(),
            Some(b"alpha beta gamma ".repeat(64))
        );
        assert_eq!(
            reader.read_member_by_name("does-not-exist", None).unwrap(),
            None
        );
        let oob = reader.read_entry_bytes(99, None).unwrap_err();
        assert_eq!(oob, "ZIP entry index out of bounds");
    }

    #[test]
    fn zip64_eocd_and_extra_field_0x0001_are_parsed_and_verified() {
        let payload = b"zip64 member payload verified by crc32";
        let mut entry = SpecEntry::deflated("big/data.bin", payload);
        entry.use_zip64_extra = true;
        let data = build_zip_with_options(
            &[entry],
            &ZipBuildOptions {
                zip64_eocd: true,
                ..Default::default()
            },
        );
        let mut reader = open_zip_slice(&data, None, None).expect("open zip64");
        assert!(reader.eocd.is_zip64);
        assert_eq!(reader.eocd.total_entries_u16, 0xFFFF);
        assert_eq!(reader.eocd.total_entries, 1);
        assert_eq!(reader.entries[0].uncomp_size, payload.len() as u64);
        assert_eq!(reader.entries[0].local_offset, 0);
        let extracted = reader
            .read_entry_bytes(0, Some(1024))
            .expect("extract zip64 entry");
        assert_eq!(extracted, payload);
    }

    #[test]
    fn rejects_crc32_mismatch_for_stored_and_deflated_entries() {
        let mut bad_stored = SpecEntry::stored("bad_stored.txt", b"authentic");
        bad_stored.override_crc = Some(0xDEAD_BEEF);
        let mut bad_deflated = SpecEntry::deflated("bad_deflated.txt", b"authentic deflated");
        bad_deflated.override_crc = Some(0xCAFE_BABE);
        let data = build_zip(&[bad_stored, bad_deflated]);

        let mut reader = open_zip_slice(&data, None, None).expect("open zip");
        let err_stored = reader.read_entry_bytes(0, None).unwrap_err();
        assert_eq!(err_stored, "Bad CRC-32 for file 'bad_stored.txt'");
        let err_deflated = reader.read_entry_bytes(1, None).unwrap_err();
        assert_eq!(err_deflated, "Bad CRC-32 for file 'bad_deflated.txt'");
    }

    #[test]
    fn rejects_encrypted_unsupported_method_corrupt_deflate_and_bad_local_header() {
        let mut enc = SpecEntry::stored("secret.txt", b"cipher");
        enc.flags |= 0x0001;
        let mut unsupported = SpecEntry::stored("bzip.txt", b"data");
        unsupported.method = 12;
        let mut bad_deflate = SpecEntry::deflated("broken.txt", b"ignored");
        bad_deflate.override_comp_payload = Some(vec![0xFF, 0x00, 0xAA, 0x55]);
        let ok_entry = SpecEntry::stored("local_corrupt.txt", b"ok");
        let mut data = build_zip(&[enc, unsupported, bad_deflate, ok_entry]);

        let mut reader = open_zip_slice(&data, None, None).expect("open zip");
        assert_eq!(
            reader.read_entry_bytes(0, None).unwrap_err(),
            "Encrypted ZIP entry not supported: secret.txt"
        );
        assert_eq!(
            reader.read_entry_bytes(1, None).unwrap_err(),
            "Unsupported ZIP compression method 12 for bzip.txt"
        );
        let err_deflate = reader.read_entry_bytes(2, None).unwrap_err();
        assert!(
            err_deflate.starts_with("Deflate decode failed for broken.txt:"),
            "unexpected deflate error: {err_deflate}"
        );

        // Corrupt local file header signature for entry 3
        let lfh_off = reader.entries[3].local_offset as usize;
        data[lfh_off] = 0x00;
        let mut reader2 = open_zip_slice(&data, None, None).expect("open zip with bad lfh");
        assert_eq!(
            reader2.read_entry_bytes(3, None).unwrap_err(),
            "Invalid local header for local_corrupt.txt"
        );
    }

    #[test]
    fn enforces_open_limits_and_streaming_uncompressed_budget() {
        let bomb_payload = vec![b'A'; 4096];
        let data = build_zip(&[
            SpecEntry::stored("a.txt", b"0123456789"),
            SpecEntry::deflated("bomb.txt", &bomb_payload),
        ]);

        let err_entries = open_zip_slice(&data, Some(1), None)
            .err()
            .expect("must reject entry count above cap");
        assert!(err_entries.contains("ZIP archive exceeds entry limit (2 > 1)"));

        let err_cd = open_zip_slice(&data, None, Some(10))
            .err()
            .expect("must reject CD size above cap");
        assert!(err_cd.contains("ZIP central directory exceeds byte limit"));

        let mut reader = open_zip_slice(&data, None, None).expect("open zip");
        let err_stored_cap = reader.read_entry_bytes(0, Some(5)).unwrap_err();
        assert!(err_stored_cap.contains("ZIP entry a.txt exceeds byte budget"));
        let err_deflate_cap = reader.read_entry_bytes(1, Some(128)).unwrap_err();
        assert!(err_deflate_cap.contains("ZIP entry bomb.txt exceeds byte budget"));
    }

    #[test]
    fn rejects_non_zip_truncated_and_corrupt_central_directory() {
        assert_eq!(
            open_zip_slice(b"short", None, None).err().as_deref(),
            Some("File is not a zip file")
        );
        assert_eq!(
            open_zip_slice(&[0u8; 64], None, None).err().as_deref(),
            Some("File is not a zip file")
        );

        // Out-of-bounds CD offset
        let bad_bounds = build_zip_with_options(
            &[SpecEntry::stored("a.txt", b"x")],
            &ZipBuildOptions {
                override_cd_offset: Some(9999),
                ..Default::default()
            },
        );
        assert_eq!(
            open_zip_slice(&bad_bounds, None, None).err().as_deref(),
            Some("Invalid central directory bounds")
        );

        // Claim more entries than CD bytes contain
        let truncated_cd = build_zip_with_options(
            &[SpecEntry::stored("a.txt", b"x")],
            &ZipBuildOptions {
                override_total_entries: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(
            open_zip_slice(&truncated_cd, None, None).err().as_deref(),
            Some("Truncated central directory")
        );

        // Corrupt central directory entry signature
        let mut bad_sig = build_zip(&[SpecEntry::stored("a.txt", b"x")]);
        let cd_off = inspect_eocd(&mut Cursor::new(&bad_sig)).unwrap().cd_offset as usize;
        bad_sig[cd_off] ^= 0xFF;
        assert_eq!(
            open_zip_slice(&bad_sig, None, None).err().as_deref(),
            Some("Invalid central directory header signature")
        );
    }
}
