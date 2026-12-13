//! Safe, bounded pure-Rust ZIP inspection and extraction for skill packages.

use crate::error::{StudioError, StudioResult};
use crate::skills::py_repr_str;
use crate::util::realpath_lenient;
use crate::zip_util::{inspect_eocd, ZipEntryInfo, ZipReader};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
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
    if info.is_dir() || file_type == 0o040000 {
        return Ok(EntryKind::Directory);
    }
    if file_type != 0 && file_type != 0o100000 {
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
    if eocd.total_entries_u16 == 0xFFFF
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
    let mut file = File::open(archive_path)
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
mod tests {
    use super::*;
    use crate::zip_util::test_zip::{
        build_zip, build_zip_with_options, SpecEntry, ZipBuildOptions,
    };
    use std::io::Cursor;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("{prefix}-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_archive(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn normalized_parts_blocks_traversal_absolute_drive_control_and_limits() {
        assert_eq!(
            normalized_parts(r"pkg\.\sub/./SKILL.md").unwrap(),
            vec!["pkg", "sub", "SKILL.md"]
        );

        let empty = normalized_parts("").unwrap_err();
        assert_eq!(empty.error_type, "InstallerError");
        assert_eq!(empty.message, "Archive contains an empty or invalid path");

        let nul = normalized_parts("ok\0evil").unwrap_err();
        assert_eq!(nul.message, "Archive contains an empty or invalid path");

        for unsafe_path in [
            "/etc/passwd",
            r"\windows\system32",
            "../escape.txt",
            "pkg/../../escape.txt",
            r"pkg\..\escape.txt",
            "C:/evil.txt",
            "./.",
        ] {
            let err = normalized_parts(unsafe_path).unwrap_err();
            assert_eq!(err.error_type, "InstallerError");
            assert_eq!(err.message, format!("Unsafe archive path: {unsafe_path}"));
        }

        let too_deep = (0..=MAX_PATH_DEPTH)
            .map(|_| "a")
            .collect::<Vec<_>>()
            .join("/");
        assert!(normalized_parts(&too_deep)
            .unwrap_err()
            .message
            .starts_with("Archive path exceeds package limits:"));

        let too_long = format!("{}/{}", "a".repeat(200), "b".repeat(320));
        assert!(normalized_parts(&too_long)
            .unwrap_err()
            .message
            .starts_with("Archive path exceeds package limits:"));

        let long_component = "x".repeat(MAX_PATH_COMPONENT_CHARS + 1);
        assert!(normalized_parts(&long_component)
            .unwrap_err()
            .message
            .starts_with("Archive path has an invalid component:"));

        assert!(normalized_parts("bad/\x07bell.txt")
            .unwrap_err()
            .message
            .starts_with("Archive path has an invalid component:"));
    }

    #[test]
    fn casefold_denylist_and_reserved_metadata_predicates() {
        assert_eq!(unicode_casefold("Straße"), "strasse");
        assert_eq!(unicode_casefold("GROẞ"), "gross");
        assert!(is_denied(&["pkg".into(), ".DS_Store".into()]));
        assert!(is_denied(&[".git".into(), "config".into()]));
        assert!(!is_denied(&["pkg".into(), "SKILL.md".into()]));
        assert!(has_reserved_metadata(&[".skill-origin.json".into()]));
        assert!(has_reserved_metadata(&["sub".into(), ".catalog_id".into()]));
        assert!(!has_reserved_metadata(&["sub".into(), "README.md".into()]));
    }

    #[test]
    fn guard_zip_directory_rejects_non_zip_multidisk_zip64_and_over_limit_headers() {
        let mut not_zip = Cursor::new(b"not a zip payload at all".to_vec());
        let err = guard_zip_directory(&mut not_zip, "custom not-zip msg").unwrap_err();
        assert_eq!(err.message, "custom not-zip msg");

        let multi_disk = build_zip_with_options(
            &[SpecEntry::stored("SKILL.md", b"hi")],
            &ZipBuildOptions {
                disk_number: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            guard_zip_directory(&mut Cursor::new(multi_disk), "bad")
                .unwrap_err()
                .message,
            "Multi-disk zip archives are not supported"
        );

        let zip64 = build_zip_with_options(
            &[SpecEntry::stored("SKILL.md", b"hi")],
            &ZipBuildOptions {
                zip64_eocd: true,
                ..Default::default()
            },
        );
        assert_eq!(
            guard_zip_directory(&mut Cursor::new(zip64), "bad")
                .unwrap_err()
                .message,
            "Zip64 skill archives are not supported"
        );

        let too_many = build_zip_with_options(
            &[SpecEntry::stored("SKILL.md", b"hi")],
            &ZipBuildOptions {
                override_total_entries: Some((MAX_ARCHIVE_ENTRIES + 1) as u16),
                ..Default::default()
            },
        );
        assert_eq!(
            guard_zip_directory(&mut Cursor::new(too_many), "bad")
                .unwrap_err()
                .message,
            format!("Archive exceeds {MAX_ARCHIVE_ENTRIES} directory entries")
        );

        let huge_cd = build_zip_with_options(
            &[SpecEntry::stored("SKILL.md", b"hi")],
            &ZipBuildOptions {
                override_cd_size: Some((MAX_CENTRAL_DIRECTORY_BYTES + 1) as u32),
                ..Default::default()
            },
        );
        assert_eq!(
            guard_zip_directory(&mut Cursor::new(huge_cd), "bad")
                .unwrap_err()
                .message,
            "Archive central directory exceeds 16 MiB"
        );

        let oob_cd = build_zip_with_options(
            &[SpecEntry::stored("SKILL.md", b"hi")],
            &ZipBuildOptions {
                override_cd_offset: Some(999_999),
                ..Default::default()
            },
        );
        assert_eq!(
            guard_zip_directory(&mut Cursor::new(oob_cd), "bad")
                .unwrap_err()
                .message,
            "Zip central directory points outside the archive"
        );
    }

    #[test]
    fn safe_extract_rejects_zip_slip_absolute_symlink_encrypted_and_reserved_metadata() {
        let tmp = TempDir::new("tofu-zipsafe-sec");

        // Zip-slip traversal
        let slip_zip = write_archive(
            &tmp.0,
            "slip.zip",
            &build_zip(&[SpecEntry::stored("../escape.txt", b"pwned")]),
        );
        let dst = tmp.0.join("out_slip");
        fs::create_dir(&dst).unwrap();
        let err = safe_extract_zip_file(&slip_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(err.message, "Unsafe archive path: ../escape.txt");
        assert!(!tmp.0.join("escape.txt").exists());

        // Absolute path
        let abs_zip = write_archive(
            &tmp.0,
            "abs.zip",
            &build_zip(&[SpecEntry::stored("/etc/shadow", b"nope")]),
        );
        let err = safe_extract_zip_file(&abs_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(err.message, "Unsafe archive path: /etc/shadow");

        // Symlink entry (mode 0o120777)
        let mut sym = SpecEntry::stored("link.txt", b"/etc/passwd");
        sym.external_attr = 0o120777 << 16;
        let sym_zip = write_archive(&tmp.0, "sym.zip", &build_zip(&[sym]));
        let err = safe_extract_zip_file(&sym_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(
            err.message,
            "Archive special file or symlink rejected: link.txt"
        );

        // FIFO special file (mode 0o010644)
        let mut fifo = SpecEntry::stored("pipe", b"");
        fifo.external_attr = 0o010644 << 16;
        let fifo_zip = write_archive(&tmp.0, "fifo.zip", &build_zip(&[fifo]));
        let err = safe_extract_zip_file(&fifo_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(
            err.message,
            "Archive special file or symlink rejected: pipe"
        );

        // Encrypted entry
        let mut enc = SpecEntry::stored("secret.md", b"cipher");
        enc.flags |= 0x0001;
        let enc_zip = write_archive(&tmp.0, "enc.zip", &build_zip(&[enc]));
        let err = safe_extract_zip_file(&enc_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(err.message, "Encrypted archive entry rejected: secret.md");

        // Reserved Tofu origin metadata
        let res_zip = write_archive(
            &tmp.0,
            "reserved.zip",
            &build_zip(&[
                SpecEntry::stored("SKILL.md", b"ok"),
                SpecEntry::stored(".skill-origin.json", b"{}"),
            ]),
        );
        let dst_res = tmp.0.join("out_res");
        fs::create_dir(&dst_res).unwrap();
        let err = safe_extract_zip_file(
            &res_zip,
            &dst_res,
            None,
            &HashSet::new(),
            1024 * 1024,
            "bad",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "Package contains reserved Tofu origin metadata"
        );

        // Pre-existing symlink inside extraction destination escaping root
        #[cfg(unix)]
        {
            let outside = tmp.0.join("outside_root");
            fs::create_dir(&outside).unwrap();
            let dst_escape = tmp.0.join("out_escape");
            fs::create_dir(&dst_escape).unwrap();
            std::os::unix::fs::symlink(&outside, dst_escape.join("sub")).unwrap();
            let esc_zip = write_archive(
                &tmp.0,
                "escape_dir.zip",
                &build_zip(&[SpecEntry::stored("sub/payload.txt", b"escaped")]),
            );
            let err = safe_extract_zip_file(
                &esc_zip,
                &dst_escape,
                None,
                &HashSet::new(),
                1024 * 1024,
                "bad",
            )
            .unwrap_err();
            assert_eq!(
                err.message,
                "Archive path escapes extraction root: sub/payload.txt"
            );
            assert!(!outside.join("payload.txt").exists());
        }
    }

    #[test]
    fn safe_extract_rejects_unicode_casefold_collisions_duplicates_and_zip_bombs() {
        let tmp = TempDir::new("tofu-zipsafe-collide");

        // Unicode casefold collision: straße.txt vs STRASSE.txt
        let casefold_zip = write_archive(
            &tmp.0,
            "casefold.zip",
            &build_zip(&[
                SpecEntry::stored("straße.txt", b"one"),
                SpecEntry::stored("STRASSE.txt", b"two"),
            ]),
        );
        let dst1 = tmp.0.join("dst1");
        fs::create_dir(&dst1).unwrap();
        let err = safe_extract_zip_file(
            &casefold_zip,
            &dst1,
            None,
            &HashSet::new(),
            1024 * 1024,
            "bad",
        )
        .unwrap_err();
        assert_eq!(err.message, "Archive path collision rejected: STRASSE.txt");

        // Exact duplicate entry
        let dup_zip = write_archive(
            &tmp.0,
            "dup.zip",
            &build_zip(&[
                SpecEntry::stored("SKILL.md", b"v1"),
                SpecEntry::stored("SKILL.md", b"v2"),
            ]),
        );
        let dst2 = tmp.0.join("dst2");
        fs::create_dir(&dst2).unwrap();
        let err = safe_extract_zip_file(&dup_zip, &dst2, None, &HashSet::new(), 1024 * 1024, "bad")
            .unwrap_err();
        assert_eq!(err.message, "Duplicate archive entry rejected: SKILL.md");

        // File vs directory casefold collision
        let dir_file_zip = write_archive(
            &tmp.0,
            "dir_file.zip",
            &build_zip(&[
                SpecEntry::stored("Docs/a.txt", b"a"),
                SpecEntry::stored("docs", b"file"),
            ]),
        );
        let dst3 = tmp.0.join("dst3");
        fs::create_dir(&dst3).unwrap();
        let err = safe_extract_zip_file(
            &dir_file_zip,
            &dst3,
            None,
            &HashSet::new(),
            1024 * 1024,
            "bad",
        )
        .unwrap_err();
        assert_eq!(err.message, "Archive path collision rejected: docs");

        // Declared size exceeds max_bytes
        let big_zip = write_archive(
            &tmp.0,
            "big.zip",
            &build_zip(&[SpecEntry::deflated("huge.bin", &vec![b'Z'; 4096])]),
        );
        let dst4 = tmp.0.join("dst4");
        fs::create_dir(&dst4).unwrap();
        let err =
            safe_extract_zip_file(&big_zip, &dst4, None, &HashSet::new(), 1024, "bad").unwrap_err();
        assert_eq!(err.message, "Package exceeds 0 MiB unpacked");

        // Zip-bomb: lies about uncomp_size (claims 10 bytes, actually inflates to 2048 bytes)
        let bomb_bytes = vec![b'A'; 2048];
        let mut bomb = SpecEntry::deflated("bomb.txt", &bomb_bytes);
        bomb.override_uncomp_size = Some(10);
        let bomb_zip = write_archive(&tmp.0, "bomb.zip", &build_zip(&[bomb]));
        let dst5 = tmp.0.join("dst5");
        fs::create_dir(&dst5).unwrap();
        let err =
            safe_extract_zip_file(&bomb_zip, &dst5, None, &HashSet::new(), 1024 * 1024, "bad")
                .unwrap_err();
        assert_eq!(
            err.message,
            "Archive entry expanded beyond its declared size"
        );

        // Lying header: claims 100 bytes, actually only 5 bytes
        let mut short_entry = SpecEntry::deflated("short.txt", b"12345");
        short_entry.override_uncomp_size = Some(100);
        let short_zip = write_archive(&tmp.0, "short.zip", &build_zip(&[short_entry]));
        let dst6 = tmp.0.join("dst6");
        fs::create_dir(&dst6).unwrap();
        let err =
            safe_extract_zip_file(&short_zip, &dst6, None, &HashSet::new(), 1024 * 1024, "bad")
                .unwrap_err();
        assert_eq!(
            err.message,
            "Archive entry size did not match its declaration"
        );
    }

    #[test]
    fn safe_extract_supports_subdir_selection_denylist_skip_and_ambiguity_rejection() {
        let tmp = TempDir::new("tofu-zipsafe-subdir");
        let zip_path = write_archive(
            &tmp.0,
            "multi.zip",
            &build_zip(&[
                SpecEntry::dir("repo-main/"),
                SpecEntry::stored("repo-main/.DS_Store", b"junk"),
                SpecEntry::stored("repo-main/skills/alpha/SKILL.md", b"alpha-skill"),
                SpecEntry::deflated("repo-main/skills/alpha/ref.txt", b"alpha-ref"),
                SpecEntry::stored("repo-main/skills/alpha/ignore.txt", b"skip-me"),
                SpecEntry::stored("repo-main/skills/beta/SKILL.md", b"beta-skill"),
            ]),
        );

        let dst = tmp.0.join("alpha_out");
        fs::create_dir(&dst).unwrap();
        let mut ignored = HashSet::new();
        ignored.insert("ignore.txt".to_string());
        let extracted = safe_extract_zip_file(
            &zip_path,
            &dst,
            Some("skills/alpha"),
            &ignored,
            1024 * 1024,
            "bad",
        )
        .unwrap();
        assert_eq!(extracted, 2);
        assert_eq!(
            fs::read_to_string(dst.join("SKILL.md")).unwrap(),
            "alpha-skill"
        );
        assert_eq!(
            fs::read_to_string(dst.join("ref.txt")).unwrap(),
            "alpha-ref"
        );
        assert!(!dst.join("ignore.txt").exists());
        assert!(!dst.join(".DS_Store").exists());

        // Missing subdir
        let dst_missing = tmp.0.join("missing_out");
        fs::create_dir(&dst_missing).unwrap();
        let err = safe_extract_zip_file(
            &zip_path,
            &dst_missing,
            Some("skills/gamma"),
            &HashSet::new(),
            1024 * 1024,
            "bad",
        )
        .unwrap_err();
        assert!(err
            .message
            .contains("was not found at an exact SKILL.md root"));

        // Ambiguous subdir matching two roots
        let ambig_zip = write_archive(
            &tmp.0,
            "ambig.zip",
            &build_zip(&[
                SpecEntry::stored("a/common/SKILL.md", b"one"),
                SpecEntry::stored("b/common/SKILL.md", b"two"),
            ]),
        );
        let dst_ambig = tmp.0.join("ambig_out");
        fs::create_dir(&dst_ambig).unwrap();
        let err = safe_extract_zip_file(
            &ambig_zip,
            &dst_ambig,
            Some("common"),
            &HashSet::new(),
            1024 * 1024,
            "bad",
        )
        .unwrap_err();
        assert!(err.message.contains("is ambiguous in the archive:"));
        assert!(err.message.contains("a/common"));
        assert!(err.message.contains("b/common"));
    }
}
