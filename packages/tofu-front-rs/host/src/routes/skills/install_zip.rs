//! Owner-global ZIP activation using the shared package installer and registry.

use super::{
    owner_global_skills_dir, read_skill_package_record, SkillReadOutcome, INSTALL_MAX_BYTES,
};
use rustix::fs::{open, openat, renameat_with, Mode, OFlags, RenameFlags};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::path::Path;
use tofu_knowledge_studio::skills::installer;

pub(super) enum Error {
    Invalid(String),
    Unavailable,
}

pub(super) fn install(data_dir: &Path, owner: i64, bytes: Vec<u8>) -> Result<Value, Error> {
    let input = tempfile::tempdir().map_err(|_| Error::Unavailable)?;
    let archive = input.path().join("source.zip");
    fs::write(&archive, bytes).map_err(|_| Error::Unavailable)?;
    let prepared = installer::op_install_prepare(&json!({
        "scope":"global",
        "source_kind":"bytes",
        "source_path":archive,
        "extract_dir":input.path().join("extracted"),
        "max_bytes":INSTALL_MAX_BYTES,
    }))
    .map_err(|error| {
        if error.error_type == "InstallerError" {
            Error::Invalid(error.message)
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
    let directory = open(
        &owner_dir,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| Error::Unavailable)?;
    let lock = openat(
        &directory,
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
        let stage_name = stage.file_name().ok_or(Error::Unavailable)?;
        let SkillReadOutcome::Ok(mut memory) =
            read_skill_package_record(&root, &stage.join("SKILL.md"), "global", stage, id, owner)
        else {
            return Err(Error::Unavailable);
        };
        let hints = installer::detect_install_hints(stage);
        renameat_with(
            &directory,
            stage_name,
            &directory,
            id,
            RenameFlags::NOREPLACE,
        )
        .map_err(|_| Error::Unavailable)?;
        memory.remove("filepath");
        memory.remove("package_dir");
        Ok(json!({"memory":memory,"replaced":false,"install_hints":hints}))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(stage);
    }
    result
}
