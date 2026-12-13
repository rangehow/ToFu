//! Streaming SHA-256 verification and hardened `.tar.zst` / `.tar.gz` extraction
//! for remote Tofu release archives (`#![forbid(unsafe_code)]`).
//!
//! Security invariants:
//! - Rejects absolute paths, `..` traversal, Windows prefixes, special device/FIFO
//!   entries, and symlinks/hardlinks whose target resolves outside `dest_root`.
//! - Enforces a bounded extraction total byte limit so a crafted zip/zstd bomb
//!   cannot exhaust disk silently.
//! - Uses constant-time digest comparison via `subtle::ConstantTimeEq`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tar::{Archive, EntryType};

use super::manifest::{ArchiveCompression, ReleaseError};

const HASH_CHUNK_BYTES: usize = 256 * 1024;
/// Upper safety ceiling for one extracted release tree (4 GiB).
const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Compute lowercase hex SHA-256 and exact byte length of a file incrementally.
pub fn sha256_file_with_len(path: &Path) -> Result<(String, u64), ReleaseError> {
    let mut file = File::open(path)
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
    fs::create_dir_all(dest_root)
        .map_err(|err| ReleaseError::Io(format!("create {}: {err}", dest_root.display())))?;
    let file = File::open(archive_path)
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
        ArchiveCompression::Zip => Err(ReleaseError::Archive(
            "zip extraction is handled by the Windows PowerShell installer; Unix slots use tar.zst/tar.gz"
                .to_owned(),
        )),
    }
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

fn extract_tar_stream<R: Read>(reader: R, dest_root: &Path) -> Result<u64, ReleaseError> {
    let mut archive = Archive::new(reader);
    let mut total_written = 0u64;
    let mut deferred_hardlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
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
        let dest = dest_root.join(&rel);
        let kind = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);

        match kind {
            EntryType::Directory => {
                fs::create_dir_all(&dest)
                    .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", dest.display())))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        ReleaseError::Io(format!("mkdir {}: {err}", parent.display()))
                    })?;
                }
                let mut out = File::create(&dest)
                    .map_err(|err| ReleaseError::Io(format!("create {}: {err}", dest.display())))?;
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = entry.read(&mut buf).map_err(|err| {
                        ReleaseError::Archive(format!("read {}: {err}", rel.display()))
                    })?;
                    if n == 0 {
                        break;
                    }
                    total_written = total_written.saturating_add(n as u64);
                    if total_written > MAX_EXTRACTED_BYTES {
                        return Err(ReleaseError::Archive(
                            "archive exceeds maximum extracted byte safety limit".to_owned(),
                        ));
                    }
                    out.write_all(&buf[..n]).map_err(|err| {
                        ReleaseError::Io(format!("write {}: {err}", dest.display()))
                    })?;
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
                        ReleaseError::Archive(format!("symlink {} has no target", rel.display()))
                    })?
                    .into_owned();
                let _ = validate_link_target(&rel, &target)?;
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        ReleaseError::Io(format!("mkdir {}: {err}", parent.display()))
                    })?;
                }
                if dest.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&dest);
                }
                create_symlink(&target, &dest)?;
            }
            EntryType::Link => {
                let target = entry
                    .link_name()
                    .map_err(|err| ReleaseError::Archive(format!("hardlink name: {err}")))?
                    .ok_or_else(|| {
                        ReleaseError::Archive(format!("hardlink {} has no target", rel.display()))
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

    for (rel, target_rel) in deferred_hardlinks {
        let dest = dest_root.join(&rel);
        let src = dest_root.join(&target_rel);
        if !src.is_file() {
            return Err(ReleaseError::Archive(format!(
                "hardlink target {} missing for {}",
                target_rel.display(),
                rel.display()
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", parent.display())))?;
        }
        if dest.symlink_metadata().is_ok() {
            let _ = fs::remove_file(&dest);
        }
        // Prefer hardlink (zero extra disk space for multicall binaries); fall back to copy.
        if fs::hard_link(&src, &dest).is_err() {
            fs::copy(&src, &dest).map_err(|err| {
                ReleaseError::Io(format!(
                    "link/copy {} -> {}: {err}",
                    src.display(),
                    dest.display()
                ))
            })?;
        }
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
    if resolved.is_file() {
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

/// Helper to create a `.tar.zst` or `.tar.gz` archive from a directory tree.
/// Used by test fixtures and release packaging utilities.
pub fn pack_directory_tar(
    source_dir: &Path,
    dest_archive: &Path,
    compression: ArchiveCompression,
) -> Result<(String, u64), ReleaseError> {
    if let Some(parent) = dest_archive.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", parent.display())))?;
    }
    let out = File::create(dest_archive)
        .map_err(|err| ReleaseError::Io(format!("create {}: {err}", dest_archive.display())))?;
    match compression {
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
                .map_err(|err| ReleaseError::Archive(format!("finish zstd: {err}")))?;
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
                .map_err(|err| ReleaseError::Archive(format!("finish gzip: {err}")))?;
        }
        ArchiveCompression::Zip => {
            return Err(ReleaseError::Archive(
                "zip packing is unsupported here".into(),
            ));
        }
    }
    sha256_file_with_len(dest_archive)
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
}
