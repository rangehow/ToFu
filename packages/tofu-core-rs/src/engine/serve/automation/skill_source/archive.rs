//! Receive one exact archive from the owner-bound native network host.
use super::*;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(super) struct ArchiveStage(PathBuf);

impl ArchiveStage {
    pub(super) fn open(data_root: &Path) -> Result<Self, String> {
        let root = data_root
            .canonicalize()
            .map_err(|_| "The skill archive data directory is unavailable")?;
        let root = root.join("automation-skill-transfers");
        let checked = tofu_knowledge_studio::skills::automation_artifacts::op_check_dir(
            &json!({"path":root,"create":true}),
        )
        .map_err(|_| "The private skill archive directory is unavailable")?;
        if checked["ok"] != true {
            return Err("The skill archive directory is not private".into());
        }
        super::metadata::private_stage(&root)
            .map(Self)
            .map_err(|_| "The private skill archive stage could not be prepared".into())
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn fetch(
        &self,
        controller: &Run<'_>,
        source: &Source,
        source_id: &str,
        cancel: &CancelToken,
    ) -> Result<PathBuf, String> {
        let owner = controller.ctx.owner_user_id;
        let host = network_host(controller)?;
        let stage = self
            .0
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or("Invalid skill archive staging identity")?;
        let receipt = host
            .request(
                "native_skill_archive",
                json!({
                    "owner_user_id":owner,"environment":source.environment,"source_id":source_id,
                    "stage":stage,"credential":source.token,
                }),
                Some(cancel),
            )
            .map_err(|_| "The managed skill archive could not be downloaded")?;
        let archive = self.0.join("archive.zip");
        verify_file(&archive, &receipt, cancel)?;
        Ok(archive)
    }
}

impl Drop for ArchiveStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn verify_file(path: &Path, receipt: &Value, cancel: &CancelToken) -> Result<(), String> {
    let policy = &provider_policy()["archives"];
    let maximum = policy["maximumBytes"]
        .as_u64()
        .expect("archive byte maximum");
    let size = receipt["bytes"]
        .as_u64()
        .filter(|bytes| (1..=maximum).contains(bytes))
        .ok_or("The skill archive receipt has an invalid size")?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "The downloaded skill archive is unavailable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "The downloaded skill archive is unavailable")?;
    let uid = fs::metadata("/proc/self")
        .map_err(|_| "The skill archive owner could not be verified")?
        .uid();
    if !metadata.is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != uid
        || metadata.len() != size
    {
        return Err("The private skill archive does not match its transfer receipt".into());
    }
    let mut digest = Sha256::new();
    let mut remaining = size as usize;
    let mut chunk = vec![
        0;
        policy["chunkBytes"]
            .as_u64()
            .expect("archive transfer chunk") as usize
    ];
    while remaining > 0 {
        if cancel.is_cancelled() {
            return Err("Skill archive validation was cancelled".into());
        }
        let amount = remaining.min(chunk.len());
        file.read_exact(&mut chunk[..amount])
            .map_err(|_| "The private skill archive was truncated")?;
        digest.update(&chunk[..amount]);
        remaining -= amount;
    }
    if file
        .read(&mut chunk[..1])
        .map_err(|_| "The skill archive length could not be confirmed")?
        != 0
        || receipt["sha256"] != format!("{:x}", digest.finalize())
    {
        return Err("The private skill archive does not match its transfer digest".into());
    }
    Ok(())
}
