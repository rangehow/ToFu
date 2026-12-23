//! Owner-global ZIP activation using the shared package installer and registry.
//!
//! Uses `renameat2(RENAME_NOREPLACE)` on Linux and cross-platform exclusive-lock
//! atomic staging + swap on non-Linux hosts so ZIP skill installation works
//! across Linux, macOS, and Windows without platform gates.

use super::{
    owner_global_skills_dir, read_skill_package_record, SkillReadOutcome, INSTALL_MAX_BYTES,
};
#[cfg(target_os = "linux")]
use rustix::fs::{open, openat, renameat_with, Mode, OFlags, RenameFlags};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use tofu_knowledge_studio::skills::installer;

pub(super) enum Error {
    Invalid(String),
    Unavailable,
}

pub(super) fn create_private_staging_dir(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

pub(super) fn write_private_archive(dir: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let archive = dir.join("source.zip");
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&archive)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(archive)
}

pub(super) fn open_install_lock_file(lock_path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            lock_path,
            OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        if fs::symlink_metadata(lock_path)
            .is_ok_and(|meta| meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Skill install lock path is not a regular file",
            ));
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Skill install lock path is not a regular file",
        ));
    }
    Ok(file)
}

pub(super) fn install(data_dir: &Path, owner: i64, bytes: Vec<u8>) -> Result<Value, Error> {
    let input = create_private_staging_dir("tofu-skill-zip-").map_err(|_| Error::Unavailable)?;
    let archive = write_private_archive(input.path(), &bytes).map_err(|_| Error::Unavailable)?;
    let prepared = installer::op_install_prepare(&json!({
        "scope":"global",
        "source_kind":"bytes",
        "source_path":archive,
        "extract_dir":input.path().join("extracted"),
        "max_bytes":INSTALL_MAX_BYTES,
    }))
    .map_err(|error| {
        if error.error_type == "InstallerError" {
            Error::Invalid(error.0.message)
        } else {
            Error::Unavailable
        }
    })?;

    let root = data_dir.canonicalize().map_err(|_| Error::Unavailable)?;
    let owner_dir = owner_global_skills_dir(&root, owner);
    let mut directory = root.clone();
    let relative = owner_dir
        .strip_prefix(&root)
        .map_err(|_| Error::Unavailable)?;
    for component in relative.components() {
        directory.push(component);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::Unavailable),
        }
        let metadata = fs::symlink_metadata(&directory).map_err(|_| Error::Unavailable)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(Error::Unavailable);
        }
    }

    #[cfg(target_os = "linux")]
    let dir_fd = {
        let dir_fd = open(
            &owner_dir,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| Error::Unavailable)?;
        let lock = openat(
            &dir_fd,
            ".install.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
        .map_err(|_| Error::Unavailable)?;
        if !lock.metadata().map_err(|_| Error::Unavailable)?.is_file() {
            return Err(Error::Unavailable);
        }
        fs2::FileExt::lock_exclusive(&lock).map_err(|_| Error::Unavailable)?;
        (dir_fd, lock)
    };

    #[cfg(not(target_os = "linux"))]
    let _lock = {
        let lock_path = owner_dir.join(".install.lock");
        let lock = open_install_lock_file(&lock_path).map_err(|_| Error::Unavailable)?;
        fs2::FileExt::lock_exclusive(&lock).map_err(|_| Error::Unavailable)?;
        lock
    };

    let staged = installer::op_install_stage(&json!({
        "skill_root":prepared["skill_root"],
        "target_root":owner_dir,
        "skill_id":prepared["skill_id"],
        "content_sha256":prepared["content_sha256"],
        "owner_user_id":owner,
        "overwrite":false,
        "max_bytes":INSTALL_MAX_BYTES,
    }))
    .map_err(|_| Error::Unavailable)?;
    let stage = Path::new(staged["stage"].as_str().ok_or(Error::Unavailable)?);
    let result = (|| {
        let id = staged["target_id"].as_str().ok_or(Error::Unavailable)?;
        let SkillReadOutcome::Ok(mut memory) =
            read_skill_package_record(&root, &stage.join("SKILL.md"), "global", stage, id, owner)
        else {
            return Err(Error::Unavailable);
        };
        let hints = installer::detect_install_hints(stage);
        #[cfg(target_os = "linux")]
        {
            let stage_name = stage.file_name().ok_or(Error::Unavailable)?;
            renameat_with(&dir_fd.0, stage_name, &dir_fd.0, id, RenameFlags::NOREPLACE)
                .map_err(|_| Error::Unavailable)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let target = owner_dir.join(id);
            if target.exists() {
                return Err(Error::Invalid(format!("Skill '{id}' already exists")));
            }
            fs::rename(stage, &target).map_err(|_| Error::Unavailable)?;
        }
        memory.remove("filepath");
        memory.remove("package_dir");
        Ok(json!({"memory":memory,"replaced":false,"install_hints":hints}))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(stage);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_dir_is_0700_and_archive_is_0600_create_new() {
        let dir = create_private_staging_dir("tofu-skill-zip-").expect("create staging dir");
        let dir_path = dir.path().to_path_buf();
        let name = dir_path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 staging dir name");
        assert!(
            name.starts_with("tofu-skill-zip-"),
            "unexpected staging dir prefix: {name}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&dir_path)
                .expect("stat staging dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "staging dir must be 0o700");
        }

        let archive = write_private_archive(&dir_path, b"PK\x03\x04").expect("write archive");
        assert_eq!(archive, dir_path.join("source.zip"));
        assert_eq!(fs::read(&archive).expect("read archive"), b"PK\x03\x04");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&archive)
                .expect("stat archive")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "source.zip must be 0o600");
        }

        let dup = write_private_archive(&dir_path, b"overwrite").expect_err("must use create_new");
        assert_eq!(dup.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&archive).expect("read archive"), b"PK\x03\x04");

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().expect("outside dir");
            let target = outside.path().join("target.zip");
            fs::write(&target, b"keep").expect("write target");
            let link_dir = tempfile::tempdir().expect("link dir");
            std::os::unix::fs::symlink(&target, link_dir.path().join("source.zip"))
                .expect("create symlink");
            assert!(
                write_private_archive(link_dir.path(), b"clobber").is_err(),
                "write_private_archive must not follow pre-planted symlink"
            );
            assert_eq!(fs::read(&target).expect("read target"), b"keep");
        }

        drop(dir);
        assert!(!dir_path.exists(), "staging dir must be removed on drop");
    }

    #[test]
    fn open_install_lock_rejects_symlinks_and_uses_0600() {
        let root = tempfile::tempdir().expect("root dir");
        let lock_path = root.path().join(".install.lock");
        let lock = open_install_lock_file(&lock_path).expect("open fresh lock");
        #[cfg(unix)]
        {
            use rustix::fs::{fcntl_getfl, OFlags};
            use rustix::io::{fcntl_getfd, FdFlags};
            use std::os::unix::fs::PermissionsExt;

            let mode = fs::symlink_metadata(&lock_path)
                .expect("stat lock")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, ".install.lock must be 0o600");
            assert!(
                fcntl_getfl(&lock)
                    .expect("getfl")
                    .contains(OFlags::NONBLOCK),
                ".install.lock must be opened with O_NONBLOCK"
            );
            assert!(
                fcntl_getfd(&lock)
                    .expect("getfd")
                    .contains(FdFlags::CLOEXEC),
                ".install.lock must be opened with O_CLOEXEC"
            );
        }
        drop(lock);

        let dir_lock = root.path().join("dir.lock");
        fs::create_dir(&dir_lock).expect("create dir lock");
        assert!(open_install_lock_file(&dir_lock).is_err());

        #[cfg(unix)]
        {
            let target = root.path().join("real.txt");
            fs::write(&target, b"untouched").expect("write target");
            let live_link = root.path().join("live.lock");
            std::os::unix::fs::symlink(&target, &live_link).expect("create live symlink");
            let live_err =
                open_install_lock_file(&live_link).expect_err("live symlink lock must be rejected");
            assert_eq!(
                live_err.raw_os_error(),
                Some(rustix::io::Errno::LOOP.raw_os_error())
            );
            assert_eq!(fs::read(&target).expect("read target"), b"untouched");

            let missing = root.path().join("missing-target");
            let dangling = root.path().join("dangling.lock");
            std::os::unix::fs::symlink(&missing, &dangling).expect("create dangling symlink");
            let dangling_err = open_install_lock_file(&dangling)
                .expect_err("dangling symlink lock must be rejected");
            assert_eq!(
                dangling_err.raw_os_error(),
                Some(rustix::io::Errno::LOOP.raw_os_error())
            );
            assert!(
                !missing.exists(),
                "dangling symlink target must not be created"
            );
        }
    }
}
