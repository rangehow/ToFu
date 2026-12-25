//! Safe, bounded pure-Rust ZIP inspection and extraction for skill packages.

use crate::error::{StudioError, StudioResult};
use crate::skills::installer::open_regular_file_nofollow;
use crate::skills::py_repr_str;
use crate::util::realpath_lenient;
use crate::zip_util::{inspect_eocd, ZipEntryInfo, ZipReader};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const MAX_FILES: usize = 2_000;
pub const MAX_DIRECTORIES: usize = 2_000;
pub const MAX_ARCHIVE_ENTRIES: u64 = 20_000;
pub const MAX_CENTRAL_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_PATH_CHARS: usize = 512;
pub const MAX_PATH_DEPTH: usize = 32;
pub const MAX_PATH_COMPONENT_CHARS: usize = 240;

pub const DENYLIST_NAMES: &[&str] = &[".DS_Store", "Thumbs.db", ".git", ".svn"];
pub const RESERVED_METADATA_NAMES: &[&str] = &[".catalog_id", ".skill-origin.json"];

pub fn unicode_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == 'ß' || ch == 'ẞ' {
            out.push_str("ss");
        } else {
            for lo in ch.to_lowercase() {
                out.push(lo);
            }
        }
    }
    out
}

pub fn normalized_parts(raw_path: &str) -> StudioResult<Vec<String>> {
    if raw_path.is_empty() || raw_path.contains('\0') {
        return Err(StudioError::installer_error(
            "Archive contains an empty or invalid path",
        ));
    }
    let value = raw_path.replace('\\', "/");
    if value.starts_with('/') {
        return Err(StudioError::installer_error(format!(
            "Unsafe archive path: {raw_path}"
        )));
    }
    let parts: Vec<String> = value
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(String::from)
        .collect();
    if parts.is_empty() || parts.iter().any(|p| p == "..") || parts[0].ends_with(':') {
        return Err(StudioError::installer_error(format!(
            "Unsafe archive path: {raw_path}"
        )));
    }
    let relative = parts.join("/");
    if relative.chars().count() > MAX_PATH_CHARS || parts.len() > MAX_PATH_DEPTH {
        return Err(StudioError::installer_error(format!(
            "Archive path exceeds package limits: {raw_path}"
        )));
    }
    if parts
        .iter()
        .any(|p| p.chars().count() > MAX_PATH_COMPONENT_CHARS || p.chars().any(|c| (c as u32) < 32))
    {
        return Err(StudioError::installer_error(format!(
            "Archive path has an invalid component: {raw_path}"
        )));
    }
    Ok(parts)
}

pub fn is_denied(parts: &[String]) -> bool {
    parts.iter().any(|p| DENYLIST_NAMES.contains(&p.as_str()))
}

pub fn has_reserved_metadata(parts: &[String]) -> bool {
    parts
        .iter()
        .any(|p| RESERVED_METADATA_NAMES.contains(&p.as_str()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    File,
}

fn zip_entry_kind(info: &ZipEntryInfo) -> StudioResult<EntryKind> {
    let mode = (info.external_attr >> 16) & 0xFFFF;
    let file_type = mode & 0o170000;
    if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
        return Err(StudioError::installer_error(format!(
            "Archive special file or symlink rejected: {}",
            info.name
        )));
    }
    if info.is_encrypted() {
        return Err(StudioError::installer_error(format!(
            "Encrypted archive entry rejected: {}",
            info.name
        )));
    }
    if info.is_dir() || file_type == 0o040000 {
        return Ok(EntryKind::Directory);
    }
    Ok(EntryKind::File)
}

pub fn guard_zip_directory<R: Read + Seek>(
    reader: &mut R,
    not_zip_message: &str,
) -> StudioResult<()> {
    let file_size = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| StudioError::installer_error(format!("Cannot inspect zip archive: {e}")))?;
    let eocd = inspect_eocd(reader)
        .map_err(|_| StudioError::installer_error(not_zip_message.to_string()))?;
    if eocd.disk_number != 0
        || eocd.cd_start_disk != 0
        || eocd.disk_entries_u16 != eocd.total_entries_u16
    {
        return Err(StudioError::installer_error(
            "Multi-disk zip archives are not supported",
        ));
    }
    if eocd.is_zip64
        || eocd.total_entries_u16 == 0xFFFF
        || eocd.cd_size_u32 == 0xFFFF_FFFF
        || eocd.cd_offset_u32 == 0xFFFF_FFFF
    {
        return Err(StudioError::installer_error(
            "Zip64 skill archives are not supported",
        ));
    }
    if (eocd.total_entries_u16 as u64) > MAX_ARCHIVE_ENTRIES {
        return Err(StudioError::installer_error(format!(
            "Archive exceeds {MAX_ARCHIVE_ENTRIES} directory entries"
        )));
    }
    if (eocd.cd_size_u32 as u64) > MAX_CENTRAL_DIRECTORY_BYTES {
        return Err(StudioError::installer_error(
            "Archive central directory exceeds 16 MiB",
        ));
    }
    let cd_end = (eocd.cd_offset_u32 as u64).saturating_add(eocd.cd_size_u32 as u64);
    if cd_end > file_size {
        return Err(StudioError::installer_error(
            "Zip central directory points outside the archive",
        ));
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| StudioError::installer_error(format!("Cannot rewind zip archive: {e}")))?;
    Ok(())
}

fn selected_zip_prefix(
    entries: &[(usize, Vec<String>, EntryKind)],
    subdir: &str,
) -> StudioResult<Vec<String>> {
    let wanted = normalized_parts(subdir.trim_matches('/'))?;
    let mut candidates: BTreeSet<Vec<String>> = BTreeSet::new();
    for (_idx, parts, kind) in entries {
        if *kind != EntryKind::File || parts.last().map(String::as_str) != Some("SKILL.md") {
            continue;
        }
        if parts.len() <= wanted.len() {
            continue;
        }
        let max_start = parts.len() - wanted.len();
        for index in 0..max_start {
            if parts[index..index + wanted.len()] == wanted[..] {
                let prefix = &parts[..index + wanted.len()];
                if parts.len() == prefix.len() + 1 && parts[prefix.len()] == "SKILL.md" {
                    candidates.insert(prefix.to_vec());
                }
            }
        }
    }
    if candidates.is_empty() {
        return Err(StudioError::installer_error(format!(
            "Sub-skill {} was not found at an exact SKILL.md root",
            py_repr_str(subdir)
        )));
    }
    if candidates.len() != 1 {
        let rendered = candidates
            .iter()
            .map(|c| c.join("/"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(StudioError::installer_error(format!(
            "Sub-skill {} is ambiguous in the archive: {rendered}",
            py_repr_str(subdir)
        )));
    }
    Ok(candidates.into_iter().next().expect("single candidate"))
}

pub fn safe_extract_zip_file(
    archive_path: &Path,
    destination: &Path,
    subdir: Option<&str>,
    ignored_paths: &HashSet<String>,
    max_bytes: u64,
    not_zip_message: &str,
) -> StudioResult<usize> {
    let (mut file, _meta) = open_regular_file_nofollow(archive_path)
        .map_err(|e| StudioError::installer_error(format!("Cannot read zip archive: {e}")))?;
    guard_zip_directory(&mut file, not_zip_message)?;
    let mut reader = ZipReader::open(
        file,
        Some(MAX_ARCHIVE_ENTRIES),
        Some(MAX_CENTRAL_DIRECTORY_BYTES),
    )
    .map_err(|e| StudioError::installer_error(format!("Invalid zip archive: {e}")))?;

    if (reader.entries.len() as u64) > MAX_ARCHIVE_ENTRIES {
        return Err(StudioError::installer_error(format!(
            "Archive exceeds {MAX_ARCHIVE_ENTRIES} directory entries"
        )));
    }

    let mut parsed_entries: Vec<(usize, Vec<String>, EntryKind)> =
        Vec::with_capacity(reader.entries.len());
    for (idx, info) in reader.entries.iter().enumerate() {
        let parts = normalized_parts(&info.name)?;
        let kind = zip_entry_kind(info)?;
        parsed_entries.push((idx, parts, kind));
    }

    let selected_prefix = match subdir {
        Some(s) if !s.is_empty() => selected_zip_prefix(&parsed_entries, s)?,
        _ => Vec::new(),
    };

    let destination_real = realpath_lenient(destination);
    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut seen_directories: HashSet<String> = HashSet::new();
    let mut seen_paths: HashMap<String, (String, &'static str)> = HashMap::new();

    for (idx, parts, kind) in parsed_entries {
        if is_denied(&parts) {
            continue;
        }
        let relative_parts: &[String] = if !selected_prefix.is_empty() {
            if parts.len() <= selected_prefix.len()
                || parts[..selected_prefix.len()] != selected_prefix[..]
            {
                continue;
            }
            &parts[selected_prefix.len()..]
        } else {
            &parts[..]
        };
        if relative_parts.is_empty() {
            continue;
        }
        if has_reserved_metadata(relative_parts) {
            return Err(StudioError::installer_error(
                "Package contains reserved Tofu origin metadata",
            ));
        }
        let relative = relative_parts.join("/");
        if ignored_paths.contains(&relative) {
            continue;
        }
        let mut target_joined = destination.to_path_buf();
        for part in relative_parts {
            target_joined.push(part);
        }
        let target = realpath_lenient(&target_joined);
        if target != destination_real && !target.starts_with(&destination_real) {
            return Err(StudioError::installer_error(format!(
                "Archive path escapes extraction root: {relative}"
            )));
        }

        let dir_parts = if kind == EntryKind::Directory {
            relative_parts
        } else {
            &relative_parts[..relative_parts.len() - 1]
        };
        for depth in 1..=dir_parts.len() {
            let directory_path = dir_parts[..depth].join("/");
            let path_key = unicode_casefold(&directory_path);
            if let Some(prev) = seen_paths.get(&path_key) {
                if prev.0 != directory_path || prev.1 != "directory" {
                    return Err(StudioError::installer_error(format!(
                        "Archive path collision rejected: {relative}"
                    )));
                }
            }
            seen_paths.insert(path_key.clone(), (directory_path, "directory"));
            seen_directories.insert(path_key);
        }
        if seen_directories.len() > MAX_DIRECTORIES {
            return Err(StudioError::installer_error(format!(
                "Package exceeds {MAX_DIRECTORIES} directories"
            )));
        }
        if kind == EntryKind::Directory {
            fs::create_dir_all(&target).map_err(|e| {
                StudioError::installer_error(format!("Cannot create directory {relative}: {e}"))
            })?;
            continue;
        }

        let path_key = unicode_casefold(&relative);
        if let Some(prev) = seen_paths.get(&path_key) {
            if prev.0 == relative && prev.1 == "file" {
                return Err(StudioError::installer_error(format!(
                    "Duplicate archive entry rejected: {relative}"
                )));
            }
            return Err(StudioError::installer_error(format!(
                "Archive path collision rejected: {relative}"
            )));
        }
        seen_paths.insert(path_key, (relative.clone(), "file"));

        let info = reader.entries[idx].clone();
        file_count += 1;
        total_bytes = total_bytes.saturating_add(info.uncomp_size);
        if file_count > MAX_FILES {
            return Err(StudioError::installer_error(format!(
                "Package exceeds {MAX_FILES} files"
            )));
        }
        if total_bytes > max_bytes {
            return Err(StudioError::installer_error(format!(
                "Package exceeds {} MiB unpacked",
                max_bytes / (1024 * 1024)
            )));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                StudioError::installer_error(format!("Cannot create parent directory: {e}"))
            })?;
        }

        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| {
                StudioError::installer_error(format!(
                    "Cannot create extracted file {relative}: {e}"
                ))
            })?;
        let cap = info.uncomp_size.min(max_bytes);
        let written = reader
            .stream_entry_with_crc(&info, Some(cap), |chunk| {
                output
                    .write_all(chunk)
                    .map_err(|e| format!("write error: {e}"))
            })
            .map_err(|e| {
                if e.contains("exceeds byte budget") {
                    StudioError::installer_error("Archive entry expanded beyond its declared size")
                } else {
                    StudioError::installer_error(format!("Invalid zip archive: {e}"))
                }
            })?;
        if written != info.uncomp_size {
            return Err(StudioError::installer_error(
                "Archive entry size did not match its declaration",
            ));
        }
    }

    Ok(file_count)
}

#[cfg(test)]
#[path = "zip_safe_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
mod nofollow_tests {
    use super::*;
    use crate::zip_util::test_zip::{build_zip, SpecEntry};
    use uuid::Uuid;

    #[test]
    fn safe_extract_zip_file_rejects_symlinked_archive() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("tofu-zip-nofollow-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let real_zip = dir.join("real.zip");
        fs::write(
            &real_zip,
            build_zip(&[SpecEntry::stored("SKILL.md", b"ok")]),
        )
        .unwrap();
        let link_zip = dir.join("link.zip");
        std::os::unix::fs::symlink(&real_zip, &link_zip).unwrap();

        let dst = dir.join("out");
        fs::create_dir(&dst).unwrap();
        let err = safe_extract_zip_file(&link_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(err.error_type, "InstallerError");
        assert!(err.message.starts_with("Cannot read zip archive:"));

        fs::remove_dir_all(&dir).unwrap();
    }
}
