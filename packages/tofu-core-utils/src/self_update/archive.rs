//! Streaming SHA-256 verification and hardened `.tar.zst` / `.tar.gz` / `.zip`
//! extraction for remote Tofu release archives (`#![forbid(unsafe_code)]`).
//!
//! Security invariants:
//! - Rejects absolute paths, `..` traversal, Windows prefixes, special device/FIFO
//!   entries, and symlinks/hardlinks whose target resolves outside `dest_root`
//!   (and rejects all symlinks inside `.zip` archives).
//! - Enforces a bounded extraction total byte limit so a crafted zip/zstd bomb
//!   cannot exhaust disk silently.
//! - Uses constant-time digest comparison via `subtle::ConstantTimeEq`.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::{DeflateDecoder, GzDecoder};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tar::{Archive, EntryType};
use tempfile::NamedTempFile;

use super::manifest::{ArchiveCompression, ReleaseError};
use crate::json_store::{open_regular_nofollow, sync_parent_dir};

const HASH_CHUNK_BYTES: usize = 256 * 1024;
/// Upper safety ceiling for one extracted release tree (4 GiB).
pub const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Compute lowercase hex SHA-256 and exact byte length of a file incrementally.
pub fn sha256_file_with_len(path: &Path) -> Result<(String, u64), ReleaseError> {
    let mut file = open_regular_nofollow(path)
        .map_err(|err| ReleaseError::Io(format!("open {}: {err}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| ReleaseError::Io(format!("read {}: {err}", path.display())))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Verify a downloaded archive's exact SHA-256 digest in constant time.
pub fn verify_file_sha256(
    path: &Path,
    expected_hex: &str,
    label: &str,
) -> Result<u64, ReleaseError> {
    let (actual_hex, len) = sha256_file_with_len(path)?;
    let expected_norm = expected_hex.trim().to_ascii_lowercase();
    if actual_hex.len() != expected_norm.len()
        || !bool::from(actual_hex.as_bytes().ct_eq(expected_norm.as_bytes()))
    {
        return Err(ReleaseError::ChecksumMismatch {
            file: label.to_owned(),
            expected: expected_norm,
            actual: actual_hex,
        });
    }
    Ok(len)
}

/// Safely unpack a verified `.tar.zst` or `.tar.gz` archive into `dest_root`.
pub fn extract_tar_archive(
    archive_path: &Path,
    compression: ArchiveCompression,
    dest_root: &Path,
) -> Result<u64, ReleaseError> {
    match fs::symlink_metadata(dest_root) {
        Ok(meta) => ensure_is_real_dir(dest_root, &meta)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dest_root).map_err(|err| {
                ReleaseError::Io(format!("create {}: {err}", dest_root.display()))
            })?;
            ensure_real_dir_root(dest_root)?;
        }
        Err(err) => {
            return Err(ReleaseError::Io(format!(
                "stat {}: {err}",
                dest_root.display()
            )));
        }
    }
    let file = open_regular_nofollow(archive_path)
        .map_err(|err| ReleaseError::Io(format!("open {}: {err}", archive_path.display())))?;
    match compression {
        ArchiveCompression::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(file)
                .map_err(|err| ReleaseError::Archive(format!("zstd init failed: {err}")))?;
            extract_tar_stream(decoder, dest_root)
        }
        ArchiveCompression::Gzip => {
            let decoder = GzDecoder::new(file);
            extract_tar_stream(decoder, dest_root)
        }
        ArchiveCompression::Zip => {
            extract_zip_reader_with_limit(file, dest_root, MAX_EXTRACTED_BYTES)
        }
    }
}

/// Safely unpack a verified `.zip` archive into `dest_root`.
pub fn extract_zip_archive(archive_path: &Path, dest_root: &Path) -> Result<u64, ReleaseError> {
    extract_tar_archive(archive_path, ArchiveCompression::Zip, dest_root)
}

const ZIP_LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP_EOCD_MIN_LEN: usize = 22;
const ZIP_MAX_COMMENT_LEN: usize = 65_535;
const ZIP_UNIX_S_IFMT: u32 = 0o170_000;
const ZIP_UNIX_S_IFLNK: u32 = 0o120_000;
const ZIP_UNIX_S_IFDIR: u32 = 0o040_000;
const ZIP_UNIX_S_IFREG: u32 = 0o100_000;

fn read_le_u16(slice: &[u8], offset: usize) -> Result<u16, ReleaseError> {
    let bytes: [u8; 2] = slice
        .get(offset..offset + 2)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| ReleaseError::Archive("truncated zip header".to_owned()))?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_le_u32(slice: &[u8], offset: usize) -> Result<u32, ReleaseError> {
    let bytes: [u8; 4] = slice
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| ReleaseError::Archive("truncated zip header".to_owned()))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_le_u64(slice: &[u8], offset: usize) -> Result<u64, ReleaseError> {
    let bytes: [u8; 8] = slice
        .get(offset..offset + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| ReleaseError::Archive("truncated zip header".to_owned()))?;
    Ok(u64::from_le_bytes(bytes))
}

/// Sanitize a raw ZIP entry path string cross-platform (rejecting both `/` and
/// `\` traversal, drive letters, leading separators, NULs, and `..` segments).
fn sanitize_zip_entry_name(raw_name: &str) -> Result<(PathBuf, bool), ReleaseError> {
    if raw_name.is_empty() || raw_name.contains('\0') {
        return Err(ReleaseError::Archive(format!(
            "unsafe zip entry path: {raw_name:?}"
        )));
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(ReleaseError::Archive(format!(
            "unsafe absolute zip entry path: {raw_name:?}"
        )));
    }
    let is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
    let mut clean = PathBuf::new();
    for part in raw_name.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(ReleaseError::Archive(format!(
                "unsafe zip entry path: {raw_name:?}"
            )));
        }
        clean.push(part);
    }
    let verified = sanitize_relative_path(&clean)?;
    Ok((verified, is_dir))
}

fn parse_zip64_extra(
    extra: &[u8],
    uncompressed: &mut u64,
    compressed: &mut u64,
    local_offset: &mut u64,
) -> Result<(), ReleaseError> {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let tag = read_le_u16(extra, pos)?;
        let size = usize::from(read_le_u16(extra, pos + 2)?);
        pos += 4;
        if pos + size > extra.len() {
            return Err(ReleaseError::Archive(
                "truncated zip extra field".to_owned(),
            ));
        }
        if tag == 0x0001 {
            let field = &extra[pos..pos + size];
            let mut cur = 0usize;
            if *uncompressed == u64::from(u32::MAX) {
                *uncompressed = read_le_u64(field, cur)?;
                cur += 8;
            }
            if *compressed == u64::from(u32::MAX) {
                *compressed = read_le_u64(field, cur)?;
                cur += 8;
            }
            if *local_offset == u64::from(u32::MAX) {
                *local_offset = read_le_u64(field, cur)?;
            }
            return Ok(());
        }
        pos += size;
    }
    Ok(())
}

struct ZipEntryMeta {
    rel_path: PathBuf,
    is_dir: bool,
    method: u16,
    expected_crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
    unix_mode: Option<u32>,
}

fn extract_zip_reader_with_limit<R: Read + Seek>(
    mut reader: R,
    dest_root: &Path,
    max_bytes: u64,
) -> Result<u64, ReleaseError> {
    ensure_real_dir_root(dest_root)?;
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|err| ReleaseError::Io(format!("seek zip end: {err}")))?;
    if file_len < ZIP_EOCD_MIN_LEN as u64 {
        return Err(ReleaseError::Archive(
            "zip archive is truncated (smaller than EOCD)".to_owned(),
        ));
    }

    let tail_len = usize::try_from(file_len.min((ZIP_EOCD_MIN_LEN + ZIP_MAX_COMMENT_LEN) as u64))
        .unwrap_or(ZIP_EOCD_MIN_LEN + ZIP_MAX_COMMENT_LEN);
    let tail_start = file_len - tail_len as u64;
    reader
        .seek(SeekFrom::Start(tail_start))
        .map_err(|err| ReleaseError::Io(format!("seek zip tail: {err}")))?;
    let mut tail = vec![0u8; tail_len];
    reader
        .read_exact(&mut tail)
        .map_err(|err| ReleaseError::Archive(format!("read zip EOCD tail: {err}")))?;

    let mut eocd_rel: Option<usize> = None;
    for pos in (0..=tail_len - ZIP_EOCD_MIN_LEN).rev() {
        if read_le_u32(&tail, pos)? == ZIP_EOCD_SIG {
            let comment_len = usize::from(read_le_u16(&tail, pos + 20)?);
            if pos + ZIP_EOCD_MIN_LEN + comment_len == tail_len {
                eocd_rel = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_rel.ok_or_else(|| {
        ReleaseError::Archive("invalid zip archive: end-of-central-directory not found".to_owned())
    })?;
    let eocd_abs = tail_start + eocd_pos as u64;

    let disk_num = read_le_u16(&tail, eocd_pos + 4)?;
    let cd_start_disk = read_le_u16(&tail, eocd_pos + 6)?;
    let entries_on_disk = u64::from(read_le_u16(&tail, eocd_pos + 8)?);
    let mut total_entries = u64::from(read_le_u16(&tail, eocd_pos + 10)?);
    let mut cd_size = u64::from(read_le_u32(&tail, eocd_pos + 12)?);
    let mut cd_offset = u64::from(read_le_u32(&tail, eocd_pos + 16)?);

    let needs_zip64 = disk_num == u16::MAX
        || cd_start_disk == u16::MAX
        || entries_on_disk == u64::from(u16::MAX)
        || total_entries == u64::from(u16::MAX)
        || cd_size == u64::from(u32::MAX)
        || cd_offset == u64::from(u32::MAX);
    if needs_zip64 {
        if eocd_abs < 20 {
            return Err(ReleaseError::Archive(
                "invalid zip64 archive: missing EOCD locator".to_owned(),
            ));
        }
        let mut locator = [0u8; 20];
        reader
            .seek(SeekFrom::Start(eocd_abs - 20))
            .map_err(|err| ReleaseError::Io(format!("seek zip64 locator: {err}")))?;
        reader
            .read_exact(&mut locator)
            .map_err(|err| ReleaseError::Archive(format!("read zip64 locator: {err}")))?;
        if read_le_u32(&locator, 0)? != ZIP64_EOCD_LOCATOR_SIG {
            return Err(ReleaseError::Archive(
                "invalid zip64 EOCD locator signature".to_owned(),
            ));
        }
        let z64_offset = read_le_u64(&locator, 8)?;
        let z64_total_disks = read_le_u32(&locator, 16)?;
        if z64_total_disks > 1 || z64_offset.saturating_add(56) > eocd_abs {
            return Err(ReleaseError::Archive(
                "invalid or multi-disk zip64 archive".to_owned(),
            ));
        }
        let mut z64 = [0u8; 56];
        reader
            .seek(SeekFrom::Start(z64_offset))
            .map_err(|err| ReleaseError::Io(format!("seek zip64 EOCD: {err}")))?;
        reader
            .read_exact(&mut z64)
            .map_err(|err| ReleaseError::Archive(format!("read zip64 EOCD: {err}")))?;
        if read_le_u32(&z64, 0)? != ZIP64_EOCD_SIG {
            return Err(ReleaseError::Archive(
                "invalid zip64 EOCD signature".to_owned(),
            ));
        }
        let z64_disk = read_le_u32(&z64, 16)?;
        let z64_cd_disk = read_le_u32(&z64, 20)?;
        let z64_disk_entries = read_le_u64(&z64, 24)?;
        total_entries = read_le_u64(&z64, 32)?;
        cd_size = read_le_u64(&z64, 40)?;
        cd_offset = read_le_u64(&z64, 48)?;
        if z64_disk != 0 || z64_cd_disk != 0 || z64_disk_entries != total_entries {
            return Err(ReleaseError::Archive(
                "multi-disk zip64 archive is unsupported".to_owned(),
            ));
        }
    } else if disk_num != 0 || cd_start_disk != 0 || entries_on_disk != total_entries {
        return Err(ReleaseError::Archive(
            "multi-disk zip archive is unsupported".to_owned(),
        ));
    }

    if cd_offset.saturating_add(cd_size) > eocd_abs || cd_size > max_bytes.max(64 * 1024 * 1024) {
        return Err(ReleaseError::Archive(
            "zip central directory out of bounds or exceeds safety limit".to_owned(),
        ));
    }
    let cd_size_usize = usize::try_from(cd_size)
        .map_err(|_| ReleaseError::Archive("zip central directory too large".to_owned()))?;
    reader
        .seek(SeekFrom::Start(cd_offset))
        .map_err(|err| ReleaseError::Io(format!("seek zip central dir: {err}")))?;
    let mut cd_buf = vec![0u8; cd_size_usize];
    reader
        .read_exact(&mut cd_buf)
        .map_err(|err| ReleaseError::Archive(format!("read zip central dir: {err}")))?;

    let mut entries = Vec::with_capacity(usize::try_from(total_entries).unwrap_or(0).min(4096));
    let mut declared_total_uncompressed = 0u64;
    let mut cursor = 0usize;
    for _ in 0..total_entries {
        if cursor + 46 > cd_buf.len() {
            return Err(ReleaseError::Archive(
                "truncated zip central directory entry".to_owned(),
            ));
        }
        if read_le_u32(&cd_buf, cursor)? != ZIP_CENTRAL_DIR_HEADER_SIG {
            return Err(ReleaseError::Archive(
                "invalid zip central directory header signature".to_owned(),
            ));
        }
        let version_made_by = read_le_u16(&cd_buf, cursor + 4)?;
        let flags = read_le_u16(&cd_buf, cursor + 8)?;
        if flags & 0x0001 != 0 {
            return Err(ReleaseError::Archive(
                "encrypted zip entries are not supported".to_owned(),
            ));
        }
        let method = read_le_u16(&cd_buf, cursor + 10)?;
        if method != 0 && method != 8 {
            return Err(ReleaseError::Archive(format!(
                "unsupported zip compression method {method}"
            )));
        }
        let expected_crc32 = read_le_u32(&cd_buf, cursor + 16)?;
        let mut compressed_size = u64::from(read_le_u32(&cd_buf, cursor + 20)?);
        let mut uncompressed_size = u64::from(read_le_u32(&cd_buf, cursor + 24)?);
        let name_len = usize::from(read_le_u16(&cd_buf, cursor + 28)?);
        let extra_len = usize::from(read_le_u16(&cd_buf, cursor + 30)?);
        let comment_len = usize::from(read_le_u16(&cd_buf, cursor + 32)?);
        let external_attr = read_le_u32(&cd_buf, cursor + 38)?;
        let mut local_header_offset = u64::from(read_le_u32(&cd_buf, cursor + 42)?);

        let name_start = cursor + 46;
        let extra_start = name_start + name_len;
        let next_cursor = extra_start + extra_len + comment_len;
        if next_cursor > cd_buf.len() {
            return Err(ReleaseError::Archive(
                "truncated zip central directory variable fields".to_owned(),
            ));
        }
        let raw_name = std::str::from_utf8(&cd_buf[name_start..extra_start])
            .map_err(|_| ReleaseError::Archive("zip entry name is not valid UTF-8".to_owned()))?;
        let extra = &cd_buf[extra_start..extra_start + extra_len];
        if uncompressed_size == u64::from(u32::MAX)
            || compressed_size == u64::from(u32::MAX)
            || local_header_offset == u64::from(u32::MAX)
        {
            parse_zip64_extra(
                extra,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            )?;
        }

        let (rel_path, trailing_dir) = sanitize_zip_entry_name(raw_name)?;
        let unix_attr = external_attr >> 16;
        let unix_type = unix_attr & ZIP_UNIX_S_IFMT;
        if unix_type == ZIP_UNIX_S_IFLNK {
            return Err(ReleaseError::Archive(format!(
                "refusing symlink entry in zip archive: {raw_name}"
            )));
        }
        if unix_type != 0 && unix_type != ZIP_UNIX_S_IFREG && unix_type != ZIP_UNIX_S_IFDIR {
            return Err(ReleaseError::Archive(format!(
                "refusing special file entry in zip archive: {raw_name}"
            )));
        }
        let is_unix_made = (version_made_by >> 8) == 3;
        let is_dos_dir = (external_attr & 0x10) != 0 && uncompressed_size == 0;
        let is_dir = trailing_dir || unix_type == ZIP_UNIX_S_IFDIR || is_dos_dir;
        let unix_mode = if is_unix_made && unix_attr != 0 {
            Some(unix_attr & 0o777)
        } else {
            None
        };

        if !is_dir {
            declared_total_uncompressed =
                declared_total_uncompressed.saturating_add(uncompressed_size);
            if declared_total_uncompressed > max_bytes {
                return Err(ReleaseError::Archive(
                    "archive exceeds maximum extracted byte safety limit".to_owned(),
                ));
            }
        }
        if !rel_path.as_os_str().is_empty() {
            entries.push(ZipEntryMeta {
                rel_path,
                is_dir,
                method,
                expected_crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
                unix_mode,
            });
        }
        cursor = next_cursor;
    }

    let mut total_written = 0u64;
    for entry in entries {
        if entry.is_dir {
            ensure_real_dir(dest_root, &entry.rel_path)?;
            continue;
        }
        if entry.local_header_offset.saturating_add(30) > cd_offset {
            return Err(ReleaseError::Archive(format!(
                "zip local header out of bounds for {}",
                entry.rel_path.display()
            )));
        }
        reader
            .seek(SeekFrom::Start(entry.local_header_offset))
            .map_err(|err| ReleaseError::Io(format!("seek zip local header: {err}")))?;
        let mut lfh = [0u8; 30];
        reader
            .read_exact(&mut lfh)
            .map_err(|err| ReleaseError::Archive(format!("read zip local header: {err}")))?;
        if read_le_u32(&lfh, 0)? != ZIP_LOCAL_FILE_HEADER_SIG {
            return Err(ReleaseError::Archive(format!(
                "invalid zip local file header signature for {}",
                entry.rel_path.display()
            )));
        }
        let local_name_len = u64::from(read_le_u16(&lfh, 26)?);
        let local_extra_len = u64::from(read_le_u16(&lfh, 28)?);
        let data_start = entry
            .local_header_offset
            .saturating_add(30)
            .saturating_add(local_name_len)
            .saturating_add(local_extra_len);
        if data_start.saturating_add(entry.compressed_size) > cd_offset {
            return Err(ReleaseError::Archive(format!(
                "zip entry data out of bounds for {}",
                entry.rel_path.display()
            )));
        }
        reader
            .seek(SeekFrom::Start(data_start))
            .map_err(|err| ReleaseError::Io(format!("seek zip entry data: {err}")))?;

        let remaining_budget = max_bytes.saturating_sub(total_written);
        if entry.uncompressed_size > remaining_budget {
            return Err(ReleaseError::Archive(
                "archive exceeds maximum extracted byte safety limit".to_owned(),
            ));
        }

        let dest = ensure_real_dir_ancestors(dest_root, &entry.rel_path)?;
        if prepare_file_dest(&dest, &entry.rel_path)? {
            fs::remove_file(&dest)
                .map_err(|err| ReleaseError::Io(format!("remove {}: {err}", dest.display())))?;
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|err| ReleaseError::Io(format!("create {}: {err}", dest.display())))?;

        let entry_limit = entry.uncompressed_size.min(remaining_budget);
        let write_res: Result<u64, ReleaseError> = (|| {
            let compressed_stream = (&mut reader).take(entry.compressed_size);
            let mut hasher = Crc32Hasher::new();
            let mut written_this = 0u64;
            let mut buf = [0u8; 64 * 1024];

            let mut copy_checked = |src: &mut dyn Read| -> Result<(), ReleaseError> {
                loop {
                    let n = src.read(&mut buf).map_err(|err| {
                        ReleaseError::Archive(format!(
                            "decompress {}: {err}",
                            entry.rel_path.display()
                        ))
                    })?;
                    if n == 0 {
                        break;
                    }
                    written_this = written_this.saturating_add(n as u64);
                    if written_this > entry_limit
                        || total_written.saturating_add(written_this) > max_bytes
                    {
                        return Err(ReleaseError::Archive(
                            "archive exceeds maximum extracted byte safety limit".to_owned(),
                        ));
                    }
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n]).map_err(|err| {
                        ReleaseError::Io(format!("write {}: {err}", dest.display()))
                    })?;
                }
                Ok(())
            };

            match entry.method {
                0 => {
                    if entry.compressed_size != entry.uncompressed_size {
                        return Err(ReleaseError::Archive(format!(
                            "stored zip entry size mismatch for {}",
                            entry.rel_path.display()
                        )));
                    }
                    let mut bounded = BoundedReader::new(compressed_stream, entry_limit);
                    copy_checked(&mut bounded)?;
                }
                8 => {
                    let mut decoder =
                        BoundedReader::new(DeflateDecoder::new(compressed_stream), entry_limit);
                    copy_checked(&mut decoder)?;
                }
                other => {
                    return Err(ReleaseError::Archive(format!(
                        "unsupported zip compression method {other}"
                    )));
                }
            }

            if written_this != entry.uncompressed_size {
                return Err(ReleaseError::Archive(format!(
                    "zip entry size mismatch for {}: expected {}, got {written_this}",
                    entry.rel_path.display(),
                    entry.uncompressed_size
                )));
            }
            let actual_crc = hasher.finalize();
            if actual_crc != entry.expected_crc32 {
                return Err(ReleaseError::Archive(format!(
                    "zip CRC-32 mismatch for {}: expected {:08x}, got {:08x}",
                    entry.rel_path.display(),
                    entry.expected_crc32,
                    actual_crc
                )));
            }
            Ok(written_this)
        })();

        match write_res {
            Ok(bytes) => {
                total_written = total_written.saturating_add(bytes);
                #[cfg(unix)]
                if let Some(mode) = entry.unix_mode {
                    use std::os::unix::fs::PermissionsExt;
                    let perms = fs::Permissions::from_mode(mode & 0o777);
                    fs::set_permissions(&dest, perms).map_err(|err| {
                        ReleaseError::Io(format!("chmod {}: {err}", dest.display()))
                    })?;
                }
            }
            Err(err) => {
                drop(out);
                let _ = fs::remove_file(&dest);
                return Err(err);
            }
        }
    }

    Ok(total_written)
}

fn sanitize_relative_path(raw: &Path) -> Result<PathBuf, ReleaseError> {
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ReleaseError::Archive(format!(
                    "unsafe archive entry path: {}",
                    raw.display()
                )));
            }
        }
    }
    Ok(clean)
}

fn validate_link_target(entry_rel: &Path, target: &Path) -> Result<PathBuf, ReleaseError> {
    if target.is_absolute() {
        return Err(ReleaseError::Archive(format!(
            "archive link {} points to absolute path {}",
            entry_rel.display(),
            target.display()
        )));
    }
    let parent = entry_rel.parent().unwrap_or_else(|| Path::new(""));
    let mut resolved = PathBuf::new();
    for comp in parent.components().chain(target.components()) {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => resolved.push(part),
            Component::ParentDir => {
                if !resolved.pop() {
                    return Err(ReleaseError::Archive(format!(
                        "archive link {} escapes extraction root via {}",
                        entry_rel.display(),
                        target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ReleaseError::Archive(format!(
                    "archive link {} has forbidden target {}",
                    entry_rel.display(),
                    target.display()
                )));
            }
        }
    }
    Ok(resolved)
}

struct BoundedReader<R> {
    inner: io::Take<R>,
    bytes_read: u64,
    max_bytes: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(reader: R, max_bytes: u64) -> Self {
        Self {
            inner: reader.take(max_bytes.saturating_add(1)),
            bytes_read: 0,
            max_bytes,
        }
    }

    fn exceeded(&self) -> bool {
        self.bytes_read > self.max_bytes
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        if self.bytes_read > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "archive exceeds maximum extracted byte safety limit",
            ));
        }
        Ok(n)
    }
}

fn ensure_is_real_dir(path: &Path, meta: &fs::Metadata) -> Result<(), ReleaseError> {
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(ReleaseError::Archive(format!(
            "refusing to traverse symlink directory {}",
            path.display()
        )));
    }
    if !ft.is_dir() {
        return Err(ReleaseError::Archive(format!(
            "expected directory at {}, found non-directory",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_real_dir_root(dest_root: &Path) -> Result<(), ReleaseError> {
    let meta = fs::symlink_metadata(dest_root)
        .map_err(|err| ReleaseError::Io(format!("stat {}: {err}", dest_root.display())))?;
    ensure_is_real_dir(dest_root, &meta)
}

fn ensure_real_dir(dest_root: &Path, rel_dir: &Path) -> Result<PathBuf, ReleaseError> {
    ensure_real_dir_root(dest_root)?;
    let mut cur = dest_root.to_path_buf();
    let mut cur_rel = PathBuf::new();
    for comp in rel_dir.components() {
        let Component::Normal(part) = comp else {
            return Err(ReleaseError::Archive(format!(
                "unsafe archive entry path: {}",
                rel_dir.display()
            )));
        };
        cur.push(part);
        cur_rel.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => ensure_is_real_dir(&cur_rel, &meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Err(create_err) = fs::create_dir(&cur) {
                    if create_err.kind() == io::ErrorKind::AlreadyExists {
                        let meta = fs::symlink_metadata(&cur).map_err(|stat_err| {
                            ReleaseError::Io(format!("stat {}: {stat_err}", cur.display()))
                        })?;
                        ensure_is_real_dir(&cur_rel, &meta)?;
                    } else {
                        return Err(ReleaseError::Io(format!(
                            "mkdir {}: {create_err}",
                            cur.display()
                        )));
                    }
                }
            }
            Err(err) => {
                return Err(ReleaseError::Io(format!("stat {}: {err}", cur.display())));
            }
        }
    }
    Ok(cur)
}

fn ensure_real_dir_ancestors(dest_root: &Path, rel: &Path) -> Result<PathBuf, ReleaseError> {
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    let parent_abs = ensure_real_dir(dest_root, parent)?;
    let Some(file_name) = rel.file_name() else {
        return Err(ReleaseError::Archive(format!(
            "unsafe archive entry path: {}",
            rel.display()
        )));
    };
    Ok(parent_abs.join(file_name))
}

fn verify_no_symlink_ancestors(dest_root: &Path, rel: &Path) -> Result<(), ReleaseError> {
    ensure_real_dir_root(dest_root)?;
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    let mut cur = dest_root.to_path_buf();
    let mut cur_rel = PathBuf::new();
    for comp in parent.components() {
        let Component::Normal(part) = comp else {
            return Err(ReleaseError::Archive(format!(
                "unsafe archive entry path: {}",
                rel.display()
            )));
        };
        cur.push(part);
        cur_rel.push(part);
        let meta = fs::symlink_metadata(&cur).map_err(|err| {
            ReleaseError::Archive(format!("missing ancestor {}: {err}", cur_rel.display()))
        })?;
        ensure_is_real_dir(&cur_rel, &meta)?;
    }
    Ok(())
}

fn reject_if_in_or_under_symlinks(
    rel: &Path,
    symlink_paths: &HashSet<PathBuf>,
    context: &str,
) -> Result<(), ReleaseError> {
    let mut cur = PathBuf::new();
    for comp in rel.components() {
        let Component::Normal(part) = comp else {
            return Err(ReleaseError::Archive(format!(
                "unsafe archive entry path: {}",
                rel.display()
            )));
        };
        cur.push(part);
        if symlink_paths.contains(&cur) {
            return Err(ReleaseError::Archive(format!(
                "{context} {} conflicts with or traverses symlink {}",
                rel.display(),
                cur.display()
            )));
        }
    }
    Ok(())
}

fn validate_symlink_chain(
    dest_root: &Path,
    entry_rel: &Path,
    target: &Path,
    deferred_symlinks: &HashSet<PathBuf>,
) -> Result<(), ReleaseError> {
    if target.as_os_str().is_empty() {
        return Err(ReleaseError::Archive(format!(
            "symlink {} has empty target",
            entry_rel.display()
        )));
    }
    let _ = validate_link_target(entry_rel, target)?;

    let parent = entry_rel.parent().unwrap_or_else(|| Path::new(""));
    let mut cur_rel = PathBuf::new();
    for comp in parent.components() {
        let Component::Normal(part) = comp else {
            return Err(ReleaseError::Archive(format!(
                "unsafe archive entry path: {}",
                entry_rel.display()
            )));
        };
        cur_rel.push(part);
        if deferred_symlinks.contains(&cur_rel) {
            return Err(ReleaseError::Archive(format!(
                "symlink {} traverses symlink ancestor {}",
                entry_rel.display(),
                cur_rel.display()
            )));
        }
        let cur_abs = dest_root.join(&cur_rel);
        let meta = fs::symlink_metadata(&cur_abs)
            .map_err(|err| ReleaseError::Io(format!("stat {}: {err}", cur_abs.display())))?;
        ensure_is_real_dir(&cur_rel, &meta)?;
    }

    let target_components: Vec<Component<'_>> = target.components().collect();
    for (idx, comp) in target_components.iter().enumerate() {
        let is_last = idx + 1 == target_components.len();
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur_rel.push(part);
                if deferred_symlinks.contains(&cur_rel) {
                    return Err(ReleaseError::Archive(format!(
                        "symlink {} chains through or targets symlink {}",
                        entry_rel.display(),
                        cur_rel.display()
                    )));
                }
                let cur_abs = dest_root.join(&cur_rel);
                match fs::symlink_metadata(&cur_abs) {
                    Ok(meta) => {
                        let ft = meta.file_type();
                        if ft.is_symlink() {
                            return Err(ReleaseError::Archive(format!(
                                "symlink {} chains through or targets symlink {}",
                                entry_rel.display(),
                                cur_rel.display()
                            )));
                        }
                        if !is_last && !ft.is_dir() {
                            return Err(ReleaseError::Archive(format!(
                                "symlink {} traverses non-directory {}",
                                entry_rel.display(),
                                cur_rel.display()
                            )));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(ReleaseError::Io(format!(
                            "stat {}: {err}",
                            cur_abs.display()
                        )));
                    }
                }
            }
            Component::ParentDir => {
                if !cur_rel.pop() {
                    return Err(ReleaseError::Archive(format!(
                        "archive link {} escapes extraction root via {}",
                        entry_rel.display(),
                        target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ReleaseError::Archive(format!(
                    "archive link {} has forbidden target {}",
                    entry_rel.display(),
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

fn prepare_file_dest(dest: &Path, rel: &Path) -> Result<bool, ReleaseError> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => Err(ReleaseError::Archive(format!(
            "refusing to overwrite existing symlink {}",
            rel.display()
        ))),
        Ok(meta) if !meta.file_type().is_file() => Err(ReleaseError::Archive(format!(
            "refusing to overwrite non-file {}",
            rel.display()
        ))),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ReleaseError::Io(format!("stat {}: {err}", dest.display()))),
    }
}

fn extract_tar_stream<R: Read>(reader: R, dest_root: &Path) -> Result<u64, ReleaseError> {
    extract_tar_stream_with_limit(reader, dest_root, MAX_EXTRACTED_BYTES)
}

fn extract_tar_stream_with_limit<R: Read>(
    reader: R,
    dest_root: &Path,
    max_bytes: u64,
) -> Result<u64, ReleaseError> {
    ensure_real_dir_root(dest_root)?;
    let mut archive = Archive::new(BoundedReader::new(reader, max_bytes));
    let mut total_written = 0u64;
    let mut deferred_hardlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut deferred_symlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut deferred_symlink_paths: HashSet<PathBuf> = HashSet::new();

    let scan_result: Result<(), ReleaseError> = (|| {
        let entries = archive
            .entries()
            .map_err(|err| ReleaseError::Archive(format!("read tar entries: {err}")))?;

        for entry_res in entries {
            let mut entry =
                entry_res.map_err(|err| ReleaseError::Archive(format!("read tar entry: {err}")))?;
            let raw_path = entry
                .path()
                .map_err(|err| ReleaseError::Archive(format!("invalid tar path: {err}")))?
                .into_owned();
            let rel = sanitize_relative_path(&raw_path)?;
            if rel.as_os_str().is_empty() {
                continue;
            }
            let kind = entry.header().entry_type();
            let mode = entry.header().mode().unwrap_or(0o644);

            match kind {
                EntryType::Directory => {
                    reject_if_in_or_under_symlinks(&rel, &deferred_symlink_paths, "directory")?;
                    ensure_real_dir(dest_root, &rel)?;
                }
                EntryType::Regular | EntryType::Continuous => {
                    if total_written.saturating_add(entry.size()) > max_bytes {
                        return Err(ReleaseError::Archive(
                            "archive exceeds maximum extracted byte safety limit".to_owned(),
                        ));
                    }
                    reject_if_in_or_under_symlinks(&rel, &deferred_symlink_paths, "file")?;
                    let dest = ensure_real_dir_ancestors(dest_root, &rel)?;
                    if prepare_file_dest(&dest, &rel)? {
                        fs::remove_file(&dest).map_err(|err| {
                            ReleaseError::Io(format!("remove {}: {err}", dest.display()))
                        })?;
                    }
                    let mut out = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&dest)
                        .map_err(|err| {
                            ReleaseError::Io(format!("create {}: {err}", dest.display()))
                        })?;
                    let write_result: Result<(), ReleaseError> = (|| {
                        let mut buf = [0u8; 64 * 1024];
                        loop {
                            let n = entry.read(&mut buf).map_err(|err| {
                                ReleaseError::Archive(format!("read {}: {err}", rel.display()))
                            })?;
                            if n == 0 {
                                break;
                            }
                            total_written = total_written.saturating_add(n as u64);
                            if total_written > max_bytes {
                                return Err(ReleaseError::Archive(
                                    "archive exceeds maximum extracted byte safety limit"
                                        .to_owned(),
                                ));
                            }
                            out.write_all(&buf[..n]).map_err(|err| {
                                ReleaseError::Io(format!("write {}: {err}", dest.display()))
                            })?;
                        }
                        Ok(())
                    })();
                    if let Err(err) = write_result {
                        drop(out);
                        let _ = fs::remove_file(&dest);
                        return Err(err);
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let perms = fs::Permissions::from_mode(mode & 0o777);
                        fs::set_permissions(&dest, perms).map_err(|err| {
                            ReleaseError::Io(format!("chmod {}: {err}", dest.display()))
                        })?;
                    }
                }
                EntryType::Symlink => {
                    let target = entry
                        .link_name()
                        .map_err(|err| ReleaseError::Archive(format!("symlink name: {err}")))?
                        .ok_or_else(|| {
                            ReleaseError::Archive(format!(
                                "symlink {} has no target",
                                rel.display()
                            ))
                        })?
                        .into_owned();
                    if target.as_os_str().is_empty() {
                        return Err(ReleaseError::Archive(format!(
                            "symlink {} has empty target",
                            rel.display()
                        )));
                    }
                    let _ = validate_link_target(&rel, &target)?;
                    if let Some(parent) = rel.parent() {
                        reject_if_in_or_under_symlinks(parent, &deferred_symlink_paths, "symlink")?;
                    }
                    if !deferred_symlink_paths.insert(rel.clone()) {
                        return Err(ReleaseError::Archive(format!(
                            "duplicate symlink entry {}",
                            rel.display()
                        )));
                    }
                    deferred_symlinks.push((rel, target));
                }
                EntryType::Link => {
                    let target = entry
                        .link_name()
                        .map_err(|err| ReleaseError::Archive(format!("hardlink name: {err}")))?
                        .ok_or_else(|| {
                            ReleaseError::Archive(format!(
                                "hardlink {} has no target",
                                rel.display()
                            ))
                        })?
                        .into_owned();
                    let target_rel = sanitize_relative_path(&target)?;
                    if target_rel.as_os_str().is_empty() {
                        return Err(ReleaseError::Archive(format!(
                            "hardlink {} has empty target",
                            rel.display()
                        )));
                    }
                    deferred_hardlinks.push((rel, target_rel));
                }
                EntryType::XHeader
                | EntryType::XGlobalHeader
                | EntryType::GNULongName
                | EntryType::GNULongLink => {}
                other => {
                    return Err(ReleaseError::Archive(format!(
                        "unsupported tar entry type {other:?} at {}",
                        rel.display()
                    )));
                }
            }
        }
        Ok(())
    })();

    let mut bounded = archive.into_inner();
    if bounded.exceeded() {
        return Err(ReleaseError::Archive(
            "archive exceeds maximum extracted byte safety limit".to_owned(),
        ));
    }
    scan_result?;

    // Drain any trailing bytes after tar's EOF marker within the same cumulative
    // stream budget so padding cannot bypass `max_bytes` and decoders verify their
    // trailers (e.g. gzip CRC32/ISIZE, zstd frame checksum/EOF).
    let drain_result = io::copy(&mut bounded, &mut io::sink());
    if bounded.exceeded() {
        return Err(ReleaseError::Archive(
            "archive exceeds maximum extracted byte safety limit".to_owned(),
        ));
    }
    drain_result
        .map_err(|err| ReleaseError::Archive(format!("read trailing archive stream: {err}")))?;

    for (rel, target_rel) in deferred_hardlinks {
        reject_if_in_or_under_symlinks(&target_rel, &deferred_symlink_paths, "hardlink target")?;
        reject_if_in_or_under_symlinks(&rel, &deferred_symlink_paths, "hardlink")?;
        verify_no_symlink_ancestors(dest_root, &target_rel)?;
        let src = dest_root.join(&target_rel);
        let src_meta = fs::symlink_metadata(&src).map_err(|_| {
            ReleaseError::Archive(format!(
                "hardlink target {} missing for {}",
                target_rel.display(),
                rel.display()
            ))
        })?;
        let src_ft = src_meta.file_type();
        if src_ft.is_symlink() {
            return Err(ReleaseError::Archive(format!(
                "hardlink target {} is a symlink for {}",
                target_rel.display(),
                rel.display()
            )));
        }
        if !src_ft.is_file() {
            return Err(ReleaseError::Archive(format!(
                "hardlink target {} is not a regular file for {}",
                target_rel.display(),
                rel.display()
            )));
        }

        let dest = ensure_real_dir_ancestors(dest_root, &rel)?;
        let exists = prepare_file_dest(&dest, &rel)?;
        if rel == target_rel {
            continue;
        }
        if exists {
            fs::remove_file(&dest)
                .map_err(|err| ReleaseError::Io(format!("remove {}: {err}", dest.display())))?;
        }
        // Prefer hardlink (zero extra disk space for multicall binaries); fall back to copy.
        if fs::hard_link(&src, &dest).is_err() {
            if total_written.saturating_add(src_meta.len()) > max_bytes {
                return Err(ReleaseError::Archive(
                    "archive exceeds maximum extracted byte safety limit".to_owned(),
                ));
            }
            let copied = fs::copy(&src, &dest).map_err(|err| {
                ReleaseError::Io(format!(
                    "link/copy {} -> {}: {err}",
                    src.display(),
                    dest.display()
                ))
            })?;
            total_written = total_written.saturating_add(copied);
        }
    }

    for (rel, target) in deferred_symlinks {
        if let Some(parent) = rel.parent() {
            reject_if_in_or_under_symlinks(parent, &deferred_symlink_paths, "symlink")?;
        }
        let dest = ensure_real_dir_ancestors(dest_root, &rel)?;
        match fs::symlink_metadata(&dest) {
            Ok(_) => {
                return Err(ReleaseError::Archive(format!(
                    "refusing to create symlink over existing entry {}",
                    rel.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ReleaseError::Io(format!("stat {}: {err}", dest.display())));
            }
        }
        validate_symlink_chain(dest_root, &rel, &target, &deferred_symlink_paths)?;
        create_symlink(&target, &dest)?;
    }

    Ok(total_written)
}

#[cfg(unix)]
fn create_symlink(target: &Path, dest: &Path) -> Result<(), ReleaseError> {
    std::os::unix::fs::symlink(target, dest).map_err(|err| {
        ReleaseError::Io(format!(
            "symlink {} -> {}: {err}",
            dest.display(),
            target.display()
        ))
    })
}

#[cfg(not(unix))]
fn create_symlink(target: &Path, dest: &Path) -> Result<(), ReleaseError> {
    let resolved = dest.parent().unwrap_or_else(|| Path::new(".")).join(target);
    if fs::symlink_metadata(&resolved).is_ok_and(|meta| meta.file_type().is_file()) {
        fs::copy(&resolved, dest)
            .map(|_| ())
            .map_err(|err| ReleaseError::Io(format!("copy symlink fallback: {err}")))
    } else {
        Err(ReleaseError::Archive(format!(
            "cannot materialize non-file symlink {} on this OS",
            dest.display()
        )))
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn reject_symlink_dest(path: &Path) -> Result<(), ReleaseError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(ReleaseError::Io(format!(
            "refusing to replace symlink {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ReleaseError::Io(format!("stat {}: {err}", path.display()))),
    }
}

/// Helper to create a `.tar.zst` or `.tar.gz` archive from a directory tree.
/// Used by test fixtures and release packaging utilities.
pub fn pack_directory_tar(
    source_dir: &Path,
    dest_archive: &Path,
    compression: ArchiveCompression,
) -> Result<(String, u64), ReleaseError> {
    if matches!(compression, ArchiveCompression::Zip) {
        return Err(ReleaseError::Archive(
            "zip packing is unsupported here".into(),
        ));
    }
    reject_symlink_dest(dest_archive)?;
    let parent = dest_archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", parent.display())))?;
    let temp = NamedTempFile::new_in(parent)
        .map_err(|err| ReleaseError::Io(format!("create temp in {}: {err}", parent.display())))?;
    let out = HashingWriter {
        inner: temp,
        hasher: Sha256::new(),
        bytes: 0,
    };
    let mut writer = match compression {
        ArchiveCompression::Zstd => {
            let encoder = zstd::stream::write::Encoder::new(out, 3)
                .map_err(|err| ReleaseError::Archive(format!("zstd encoder init: {err}")))?;
            let mut builder = tar::Builder::new(encoder);
            builder.follow_symlinks(false);
            append_dir_sorted(&mut builder, source_dir, Path::new(""))?;
            let encoder = builder
                .into_inner()
                .map_err(|err| ReleaseError::Archive(format!("finish tar: {err}")))?;
            encoder
                .finish()
                .map_err(|err| ReleaseError::Archive(format!("finish zstd: {err}")))?
        }
        ArchiveCompression::Gzip => {
            let encoder = flate2::write::GzEncoder::new(out, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            builder.follow_symlinks(false);
            append_dir_sorted(&mut builder, source_dir, Path::new(""))?;
            let encoder = builder
                .into_inner()
                .map_err(|err| ReleaseError::Archive(format!("finish tar: {err}")))?;
            encoder
                .finish()
                .map_err(|err| ReleaseError::Archive(format!("finish gzip: {err}")))?
        }
        ArchiveCompression::Zip => {
            return Err(ReleaseError::Archive(
                "zip packing is unsupported here".into(),
            ));
        }
    };
    writer
        .flush()
        .map_err(|err| ReleaseError::Io(format!("flush {}: {err}", dest_archive.display())))?;
    let digest = hex::encode(writer.hasher.finalize());
    let len = writer.bytes;
    let temp = writer.inner;
    temp.as_file()
        .sync_all()
        .map_err(|err| ReleaseError::Io(format!("fsync {}: {err}", dest_archive.display())))?;
    reject_symlink_dest(dest_archive)?;
    temp.persist(dest_archive).map_err(|err| {
        ReleaseError::Io(format!("persist {}: {}", dest_archive.display(), err.error))
    })?;
    sync_parent_dir(parent)
        .map_err(|err| ReleaseError::Io(format!("fsync dir {}: {err}", parent.display())))?;
    Ok((digest, len))
}

fn append_dir_sorted<W: Write>(
    builder: &mut tar::Builder<W>,
    dir: &Path,
    prefix: &Path,
) -> Result<(), ReleaseError> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|err| ReleaseError::Io(format!("read_dir {}: {err}", dir.display())))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|err| ReleaseError::Io(format!("read_dir {}: {err}", dir.display())))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = prefix.join(entry.file_name());
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| ReleaseError::Io(format!("stat {}: {err}", path.display())))?;
        if meta.file_type().is_dir() {
            builder.append_dir(&rel, &path).map_err(|err| {
                ReleaseError::Archive(format!("append dir {}: {err}", rel.display()))
            })?;
            append_dir_sorted(builder, &path, &rel)?;
        } else {
            builder
                .append_path_with_name(&path, &rel)
                .map_err(|err| ReleaseError::Archive(format!("append {}: {err}", rel.display())))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn pack_verify_and_extract_zstd_and_gzip_round_trip() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("VERSION"), "0.20.0\n").unwrap();
        fs::write(src.join("bin/tofu"), b"#!/bin/sh\necho tofu\n").unwrap();

        for (ext, comp) in [
            ("tar.zst", ArchiveCompression::Zstd),
            ("tar.gz", ArchiveCompression::Gzip),
        ] {
            let archive = tmp.path().join(format!("bundle.{ext}"));
            let (sha, len) = pack_directory_tar(&src, &archive, comp).unwrap();
            assert!(len > 0);
            verify_file_sha256(&archive, &sha, ext).unwrap();
            assert!(matches!(
                verify_file_sha256(&archive, &"0".repeat(64), ext),
                Err(ReleaseError::ChecksumMismatch { .. })
            ));

            let dest = tmp.path().join(format!("out-{ext}"));
            let written = extract_tar_archive(&archive, comp, &dest).unwrap();
            assert!(written > 0);
            assert_eq!(
                fs::read_to_string(dest.join("VERSION")).unwrap(),
                "0.20.0\n"
            );
            assert_eq!(
                fs::read_to_string(dest.join("bin/tofu")).unwrap(),
                "#!/bin/sh\necho tofu\n"
            );
        }
    }

    #[test]
    fn rejects_symlink_escape_and_parent_traversal() {
        match sanitize_relative_path(Path::new("../escape")) {
            Err(ReleaseError::Archive(msg)) => {
                assert!(msg.contains("unsafe archive entry path"), "msg={msg}");
                assert!(msg.contains("../escape"), "msg={msg}");
            }
            other => panic!("expected ReleaseError::Archive for ../escape, got {other:?}"),
        }
        match sanitize_relative_path(Path::new("/etc/passwd")) {
            Err(ReleaseError::Archive(msg)) => {
                assert!(msg.contains("unsafe archive entry path"), "msg={msg}");
                assert!(msg.contains("/etc/passwd"), "msg={msg}");
            }
            other => panic!("expected ReleaseError::Archive for /etc/passwd, got {other:?}"),
        }
        match validate_link_target(Path::new("bin/x"), Path::new("../../outside")) {
            Err(ReleaseError::Archive(msg)) => {
                assert!(msg.contains("escapes extraction root"), "msg={msg}");
            }
            other => panic!("expected ReleaseError::Archive for escape link, got {other:?}"),
        }
        match validate_link_target(Path::new("bin/x"), Path::new("/etc/passwd")) {
            Err(ReleaseError::Archive(msg)) => {
                assert!(msg.contains("points to absolute path"), "msg={msg}");
            }
            other => panic!("expected ReleaseError::Archive for absolute link, got {other:?}"),
        }
        let resolved =
            validate_link_target(Path::new("bin/x"), Path::new("../VERSION")).expect("valid link");
        assert_eq!(resolved, PathBuf::from("VERSION"));
    }

    fn append_dir_entry<W: Write>(builder: &mut tar::Builder<W>, path: &str) {
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(EntryType::Directory);
        hdr.set_size(0);
        hdr.set_mode(0o755);
        hdr.set_cksum();
        builder.append_data(&mut hdr, path, io::empty()).unwrap();
    }

    fn append_file_entry<W: Write>(builder: &mut tar::Builder<W>, path: &str, data: &[u8]) {
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(EntryType::Regular);
        hdr.set_size(data.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        builder.append_data(&mut hdr, path, data).unwrap();
    }

    fn append_link_entry<W: Write>(
        builder: &mut tar::Builder<W>,
        kind: EntryType,
        path: &str,
        target: &str,
    ) {
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(kind);
        hdr.set_size(0);
        hdr.set_mode(0o777);
        hdr.set_cksum();
        builder.append_link(&mut hdr, path, target).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_two_step_symlink_chain_tar_escape() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("root");
        fs::create_dir(&dest).unwrap();

        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            append_dir_entry(&mut builder, "dir");
            append_link_entry(&mut builder, EntryType::Symlink, "dir/up", "..");
            append_link_entry(&mut builder, EntryType::Symlink, "dir/up/out", "..");
            append_file_entry(&mut builder, "dir/up/out/pwn", b"escaped");
            builder.finish().unwrap();
        }

        let res = extract_tar_stream_with_limit(tar_bytes.as_slice(), &dest, MAX_EXTRACTED_BYTES);
        assert!(
            matches!(res, Err(ReleaseError::Archive(_))),
            "expected symlink-chain escape rejection, got {res:?}"
        );
        assert!(
            !tmp.path().join("pwn").exists(),
            "escape file must not be written outside dest_root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hardlink_to_symlink() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("root");
        fs::create_dir(&dest).unwrap();

        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            append_file_entry(&mut builder, "real.txt", b"secret");
            append_link_entry(&mut builder, EntryType::Symlink, "alias", "real.txt");
            append_link_entry(&mut builder, EntryType::Link, "steal", "alias");
            builder.finish().unwrap();
        }

        let res = extract_tar_stream_with_limit(tar_bytes.as_slice(), &dest, MAX_EXTRACTED_BYTES);
        assert!(
            matches!(res, Err(ReleaseError::Archive(_))),
            "expected hardlink-to-symlink rejection, got {res:?}"
        );
        assert!(fs::symlink_metadata(dest.join("steal")).is_err());

        // Also reject hardlink targeting a pre-existing symlink inside dest_root.
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, b"outside").unwrap();
        let dest2 = tmp.path().join("root2");
        fs::create_dir(&dest2).unwrap();
        std::os::unix::fs::symlink(&outside, dest2.join("pre")).unwrap();

        let mut tar_bytes2 = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes2);
            append_link_entry(&mut builder, EntryType::Link, "steal2", "pre");
            builder.finish().unwrap();
        }
        let res2 =
            extract_tar_stream_with_limit(tar_bytes2.as_slice(), &dest2, MAX_EXTRACTED_BYTES);
        assert!(
            matches!(res2, Err(ReleaseError::Archive(_))),
            "expected hardlink-to-preexisting-symlink rejection, got {res2:?}"
        );
    }

    #[test]
    fn rejects_oversized_non_regular_tar_stream() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("root");
        fs::create_dir(&dest).unwrap();

        // Zero regular-file bytes, only empty directory headers + tar EOF padding (> 2048 bytes).
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for i in 0..8 {
                append_dir_entry(&mut builder, &format!("d{i}"));
            }
            builder.finish().unwrap();
        }
        assert!(tar_bytes.len() > 2048);

        let res = extract_tar_stream_with_limit(tar_bytes.as_slice(), &dest, 2048);
        match res {
            Err(ReleaseError::Archive(msg)) => {
                assert!(msg.contains("safety limit"), "unexpected msg={msg}");
            }
            other => panic!("expected oversized non-regular tar rejection, got {other:?}"),
        }

        // Also reject trailing zero padding past the tar end-of-archive blocks.
        let mut padded_tar = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut padded_tar);
            append_file_entry(&mut builder, "empty", b"");
            builder.finish().unwrap();
        }
        padded_tar.resize(8192, 0);
        let dest2 = tmp.path().join("root2");
        fs::create_dir(&dest2).unwrap();
        let res2 = extract_tar_stream_with_limit(padded_tar.as_slice(), &dest2, 2048);
        assert!(
            matches!(res2, Err(ReleaseError::Archive(_))),
            "expected oversized trailing-padding rejection, got {res2:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn enforces_symlink_chaining_preexisting_symlinks_and_allows_valid_links() {
        let tmp = TempDir::new().unwrap();

        // Lexical collapse bypass: `dir/a -> ..` and `b -> dir/a/../escape`.
        let dest1 = tmp.path().join("r1");
        fs::create_dir(&dest1).unwrap();
        let mut tar1 = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar1);
            append_dir_entry(&mut b, "dir");
            append_link_entry(&mut b, EntryType::Symlink, "dir/a", "..");
            append_link_entry(&mut b, EntryType::Symlink, "b", "dir/a/../escape");
            b.finish().unwrap();
        }
        assert!(matches!(
            extract_tar_stream_with_limit(tar1.as_slice(), &dest1, MAX_EXTRACTED_BYTES),
            Err(ReleaseError::Archive(_))
        ));

        // Direct symlink-to-symlink chain (even in reverse archive order).
        let dest2 = tmp.path().join("r2");
        fs::create_dir(&dest2).unwrap();
        let mut tar2 = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar2);
            append_file_entry(&mut b, "VERSION", b"1.0\n");
            append_link_entry(&mut b, EntryType::Symlink, "chain", "first");
            append_link_entry(&mut b, EntryType::Symlink, "first", "VERSION");
            b.finish().unwrap();
        }
        assert!(matches!(
            extract_tar_stream_with_limit(tar2.as_slice(), &dest2, MAX_EXTRACTED_BYTES),
            Err(ReleaseError::Archive(_))
        ));

        // Pre-existing symlink at dest file and at dest_root.
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, b"keep").unwrap();
        let dest3 = tmp.path().join("r3");
        fs::create_dir(&dest3).unwrap();
        std::os::unix::fs::symlink(&outside, dest3.join("file.txt")).unwrap();
        let mut tar3 = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar3);
            append_file_entry(&mut b, "file.txt", b"clobber");
            b.finish().unwrap();
        }
        assert!(matches!(
            extract_tar_stream_with_limit(tar3.as_slice(), &dest3, MAX_EXTRACTED_BYTES),
            Err(ReleaseError::Archive(_))
        ));
        assert_eq!(fs::read(&outside).unwrap(), b"keep");

        let real_outside_dir = tmp.path().join("outside-dir");
        fs::create_dir(&real_outside_dir).unwrap();
        let link_root = tmp.path().join("link-root");
        std::os::unix::fs::symlink(&real_outside_dir, &link_root).unwrap();
        assert!(matches!(
            extract_tar_stream_with_limit(tar3.as_slice(), &link_root, MAX_EXTRACTED_BYTES),
            Err(ReleaseError::Archive(_))
        ));

        // Valid intra-root relative symlink and hardlink succeed.
        let dest4 = tmp.path().join("r4");
        fs::create_dir(&dest4).unwrap();
        let mut tar4 = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar4);
            append_file_entry(&mut b, "VERSION", b"1.0\n");
            append_dir_entry(&mut b, "bin");
            append_link_entry(&mut b, EntryType::Symlink, "bin/ver", "../VERSION");
            append_link_entry(&mut b, EntryType::Link, "VERSION.hard", "VERSION");
            b.finish().unwrap();
        }
        extract_tar_stream_with_limit(tar4.as_slice(), &dest4, MAX_EXTRACTED_BYTES)
            .expect("valid symlink and hardlink must succeed");
        assert_eq!(fs::read(dest4.join("bin/ver")).unwrap(), b"1.0\n");
        assert_eq!(fs::read(dest4.join("VERSION.hard")).unwrap(), b"1.0\n");
    }

    #[test]
    fn rejects_corrupt_gzip_trailer_in_extract_tar_archive() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("VERSION"), b"1.0\n").unwrap();
        let archive = tmp.path().join("bad.tar.gz");
        pack_directory_tar(&src, &archive, ArchiveCompression::Gzip).unwrap();
        let mut raw = fs::read(&archive).unwrap();
        let len = raw.len();
        raw[len - 6] ^= 0xff;
        fs::write(&archive, &raw).unwrap();

        let dest = tmp.path().join("out");
        assert!(matches!(
            extract_tar_archive(&archive, ArchiveCompression::Gzip, &dest),
            Err(ReleaseError::Archive(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn w32_archive_rejects_symlinks_fifos_and_hashes_stream_on_pack() {
        use crate::json_store::{test_make_fifo, test_run_nonblocking};
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("VERSION"), b"1.2.3\n").unwrap();
        fs::write(src.join("payload.bin"), vec![0x5au8; 64 * 1024]).unwrap();

        for (ext, comp) in [
            ("tar.zst", ArchiveCompression::Zstd),
            ("tar.gz", ArchiveCompression::Gzip),
        ] {
            let out_dir = tmp.path().join(format!("pack-{ext}"));
            let archive = out_dir.join(format!("release.{ext}"));
            let (sha, len) = pack_directory_tar(&src, &archive, comp).unwrap();
            let raw = fs::read(&archive).unwrap();
            assert_eq!(len, raw.len() as u64);
            assert_eq!(sha, tofu_bytes_util::sha256_hex(&raw));
            assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 1);

            let victim = out_dir.join("victim.bin");
            fs::write(&victim, b"keep").unwrap();
            let dest_link = out_dir.join(format!("link.{ext}"));
            symlink(&victim, &dest_link).unwrap();
            assert!(
                matches!(
                    pack_directory_tar(&src, &dest_link, comp),
                    Err(ReleaseError::Io(_))
                ),
                "pack must refuse symlink dest for {ext}"
            );
            assert!(fs::symlink_metadata(&dest_link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read(&victim).unwrap(), b"keep");
            assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 3);
        }

        let zip_dir = tmp.path().join("pack-zip");
        fs::create_dir(&zip_dir).unwrap();
        assert!(matches!(
            pack_directory_tar(&src, &zip_dir.join("x.zip"), ArchiveCompression::Zip),
            Err(ReleaseError::Archive(_))
        ));
        assert_eq!(fs::read_dir(&zip_dir).unwrap().count(), 0);

        let real_gz = tmp.path().join("pack-tar.gz/release.tar.gz");
        let link_gz = tmp.path().join("input-link.tar.gz");
        symlink(&real_gz, &link_gz).unwrap();
        assert!(matches!(
            sha256_file_with_len(&link_gz),
            Err(ReleaseError::Io(_))
        ));
        assert!(matches!(
            extract_tar_archive(&link_gz, ArchiveCompression::Gzip, &tmp.path().join("ext1")),
            Err(ReleaseError::Io(_))
        ));

        let fifo = tmp.path().join("input.fifo");
        test_make_fifo(&fifo);
        let fifo_hash = fifo.clone();
        let hash_res = test_run_nonblocking(&fifo, "sha256_file_with_len", move || {
            sha256_file_with_len(&fifo_hash)
        });
        assert!(matches!(hash_res, Err(ReleaseError::Io(_))));

        let fifo_ext = fifo.clone();
        let ext_dir = tmp.path().join("ext2");
        let ext_res = test_run_nonblocking(&fifo, "extract_tar_archive", move || {
            extract_tar_archive(&fifo_ext, ArchiveCompression::Gzip, &ext_dir)
        });
        assert!(matches!(ext_res, Err(ReleaseError::Io(_))));
    }

    fn build_test_zip(entries: &[(&str, &[u8], u16, u32, Option<u32>, Option<u32>)]) -> Vec<u8> {
        use flate2::write::DeflateEncoder;
        use flate2::Compression;

        let mut out = Vec::new();
        let mut central = Vec::new();

        for &(name, data, method, external_attr, override_crc, override_uncompressed) in entries {
            let local_offset = out.len() as u32;
            let mut crc_hasher = Crc32Hasher::new();
            crc_hasher.update(data);
            let crc = override_crc.unwrap_or_else(|| crc_hasher.finalize());
            let compressed = match method {
                0 => data.to_vec(),
                8 => {
                    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                    enc.write_all(data).unwrap();
                    enc.finish().unwrap()
                }
                _ => panic!("unsupported test method"),
            };
            let uncompressed_len = override_uncompressed.unwrap_or(data.len() as u32);
            let compressed_len = compressed.len() as u32;
            let name_bytes = name.as_bytes();
            let name_len = name_bytes.len() as u16;

            // Local file header
            out.extend_from_slice(&ZIP_LOCAL_FILE_HEADER_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&compressed_len.to_le_bytes());
            out.extend_from_slice(&uncompressed_len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);

            // Central directory header
            central.extend_from_slice(&ZIP_CENTRAL_DIR_HEADER_SIG.to_le_bytes());
            central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // Unix made-by
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&compressed_len.to_le_bytes());
            central.extend_from_slice(&uncompressed_len.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&external_attr.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&central);

        // End of Central Directory
        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_extract_round_trip_supports_stored_and_deflate_entries() {
        let tmp = TempDir::new().unwrap();
        let big_payload = "tofu-windows-update-payload\n".repeat(512);
        let zip_bytes = build_test_zip(&[
            ("bin/", b"", 0, (0o040_755u32) << 16, None, None),
            ("VERSION", b"0.20.0\n", 0, (0o100_644u32) << 16, None, None),
            (
                "bin/tofu.exe",
                big_payload.as_bytes(),
                8,
                (0o100_755u32) << 16,
                None,
                None,
            ),
        ]);
        let archive = tmp.path().join("release.zip");
        fs::write(&archive, &zip_bytes).unwrap();
        let dest = tmp.path().join("extracted");
        let written = extract_tar_archive(&archive, ArchiveCompression::Zip, &dest).unwrap();
        assert_eq!(written, (b"0.20.0\n".len() + big_payload.len()) as u64);
        assert_eq!(
            fs::read_to_string(dest.join("VERSION")).unwrap(),
            "0.20.0\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join("bin/tofu.exe")).unwrap(),
            big_payload
        );
    }

    #[test]
    fn zip_extract_rejects_traversal_symlinks_bombs_and_bad_crc() {
        let tmp = TempDir::new().unwrap();

        // 1. Path traversal (Unix slash, Windows backslash, absolute, drive prefix)
        for bad_name in [
            "../escape.txt",
            "dir/../../escape.txt",
            r"..\escape.txt",
            "/etc/passwd",
            r"C:\Windows\evil.dll",
        ] {
            let bytes = build_test_zip(&[(bad_name, b"pwn", 0, (0o100_644u32) << 16, None, None)]);
            let dest = tmp.path().join("trav");
            fs::create_dir_all(&dest).unwrap();
            assert!(
                matches!(
                    extract_zip_reader_with_limit(io::Cursor::new(&bytes), &dest, 1024 * 1024),
                    Err(ReleaseError::Archive(_))
                ),
                "expected traversal rejection for {bad_name}"
            );
        }

        // 2. Unix symlink entry rejected
        let symlink_zip = build_test_zip(&[(
            "link.txt",
            b"../outside",
            0,
            (0o120_777u32) << 16,
            None,
            None,
        )]);
        let dest_sym = tmp.path().join("sym");
        fs::create_dir(&dest_sym).unwrap();
        assert!(matches!(
            extract_zip_reader_with_limit(io::Cursor::new(&symlink_zip), &dest_sym, 1024 * 1024),
            Err(ReleaseError::Archive(ref m)) if m.contains("symlink")
        ));

        // 3. Zip bomb: both declared oversize AND forged small header with inflated payload > limit
        let bomb_payload = vec![b'A'; 16_384];
        let declared_bomb = build_test_zip(&[(
            "bomb.bin",
            &bomb_payload,
            8,
            (0o100_644u32) << 16,
            None,
            None,
        )]);
        let dest_b1 = tmp.path().join("bomb1");
        fs::create_dir(&dest_b1).unwrap();
        assert!(matches!(
            extract_zip_reader_with_limit(io::Cursor::new(&declared_bomb), &dest_b1, 1024),
            Err(ReleaseError::Archive(ref m)) if m.contains("safety limit")
        ));

        let forged_bomb = build_test_zip(&[(
            "forged.bin",
            &bomb_payload,
            8,
            (0o100_644u32) << 16,
            None,
            Some(128),
        )]);
        let dest_b2 = tmp.path().join("bomb2");
        fs::create_dir(&dest_b2).unwrap();
        assert!(matches!(
            extract_zip_reader_with_limit(io::Cursor::new(&forged_bomb), &dest_b2, 1024),
            Err(ReleaseError::Archive(_))
        ));
        assert!(!dest_b2.join("forged.bin").exists());

        // 4. CRC-32 mismatch rejected and partial output cleaned up
        let bad_crc = build_test_zip(&[(
            "corrupt.txt",
            b"hello world",
            8,
            (0o100_644u32) << 16,
            Some(0xDEAD_BEEF),
            None,
        )]);
        let dest_crc = tmp.path().join("crc");
        fs::create_dir(&dest_crc).unwrap();
        assert!(matches!(
            extract_zip_reader_with_limit(io::Cursor::new(&bad_crc), &dest_crc, 1024 * 1024),
            Err(ReleaseError::Archive(ref m)) if m.contains("CRC-32")
        ));
        assert!(!dest_crc.join("corrupt.txt").exists());
    }
}
