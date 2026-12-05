//! Durable intent for creating a managed integration checkout.

use super::{integration_writer, lane_err, lanes_git, project_identity};
use crate::error::{ProjectError, ProjectResult};
use crate::landing_ops_core::mq_atomic_write;
use fs2::FileExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

pub struct ManagedWriter {
    _admission: File,
    intent: PathBuf,
    pub project: PathBuf,
    pub checkout: PathBuf,
    pub base: String,
}

pub fn create_integration_writer(
    project: &Path,
    managed_root: &Path,
    owner: i64,
    safe_work: &str,
) -> ProjectResult<ManagedWriter> {
    if owner <= 0
        || safe_work.is_empty()
        || !safe_work
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        || matches!(safe_work, "." | "..")
    {
        return Err(lane_err("Invalid integration writer identity"));
    }
    let env = HashMap::new();
    let (project, common) = project_identity(project)?;
    fs::create_dir_all(managed_root)
        .map_err(|error| lane_err(format!("Cannot open managed workspace root: {error}")))?;
    let managed_root = fs::canonicalize(managed_root)
        .map_err(|error| lane_err(format!("Cannot resolve managed workspace root: {error}")))?;
    let project_key = format!("{:x}", Sha256::digest(project.to_string_lossy().as_bytes()));
    let parent = managed_root
        .join(&project_key[..12])
        .join(format!("u{owner}"));
    fs::create_dir_all(&parent)
        .map_err(|error| lane_err(format!("Cannot prepare managed workspace parent: {error}")))?;
    if fs::canonicalize(&parent).ok().as_ref() != Some(&parent) {
        return Err(lane_err(
            "Managed workspace parent moved outside its registered directory",
        ));
    }
    let checkout = parent.join(safe_work);
    let checkout_path = checkout
        .to_str()
        .ok_or_else(|| lane_err("Managed workspace path is not UTF-8"))?;
    let metadata = common.join("tofu-integration");
    fs::create_dir_all(&metadata).map_err(|error| {
        lane_err(format!(
            "Cannot prepare integration intent directory: {error}"
        ))
    })?;
    let key = format!("{:x}", Sha256::digest(checkout_path.as_bytes()));
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(metadata.join(format!("{key}.lock")))
        .map_err(|error| lane_err(format!("Cannot open integration writer lease: {error}")))?;
    lock.try_lock_exclusive().map_err(|error| {
        ProjectError::workspace_busy(format!("Integration writer lease unavailable: {error}"))
    })?;
    let intent = metadata.join(format!("{key}.create.json"));
    let git = |args: &[&str], check| lanes_git(&project, args, &env, &[], "", None, check);
    let revision = |name: &str| -> ProjectResult<Option<String>> {
        let reply = git(&["rev-parse", "--verify", "--quiet", name], false)?;
        match reply.code {
            0 => Ok(Some(reply.stdout_str().trim().to_owned())),
            1 if reply.stderr.is_empty() => Ok(None),
            _ => Err(lane_err("Cannot read integration revision")),
        }
    };
    let frozen = match fs::read(&intent) {
        Ok(data) => serde_json::from_slice::<Value>(&data)
            .map_err(|_| lane_err("Invalid managed writer intent"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if checkout.symlink_metadata().is_ok() {
                return Err(ProjectError::workspace_busy(
                    "Managed checkout already exists without its creation intent",
                ));
            }
            let head = revision("HEAD")?.ok_or_else(|| lane_err("The project has no commits"))?;
            let candidate = revision("refs/tofu/candidate")?.unwrap_or_else(|| head.clone());
            if git(&["merge-base", &head, &candidate], false)?.code != 0 {
                return Err(ProjectError::workspace_busy(
                    "The integration candidate belongs to a different history",
                ));
            }
            let frozen = json!({"owner":owner,"project":project,"checkout":checkout,"work":safe_work,"base":candidate});
            let file = intent
                .to_str()
                .ok_or_else(|| lane_err("Integration intent path is not UTF-8"))?;
            mq_atomic_write(file, &frozen)?;
            frozen
        }
        Err(error) => {
            return Err(lane_err(format!(
                "Cannot read managed writer intent: {error}"
            )))
        }
    };
    let base = frozen["base"]
        .as_str()
        .filter(|oid| {
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or_else(|| lane_err("Invalid integration starting commit"))?;
    if frozen["owner"] != owner
        || frozen["project"] != json!(project)
        || frozen["checkout"] != json!(checkout)
        || frozen["work"] != safe_work
    {
        return Err(lane_err("Managed writer intent changed its binding"));
    }
    if !checkout.exists() {
        git(
            &["worktree", "add", "--detach", "--", checkout_path, base],
            true,
        )?;
    }
    let writer = integration_writer(&project, &checkout)?;
    if writer.checkout != checkout {
        return Err(lane_err("Managed writer checkout changed its path"));
    }
    Ok(ManagedWriter {
        _admission: lock,
        intent,
        project,
        checkout,
        base: base.to_owned(),
    })
}

impl ManagedWriter {
    /// A confirmed registration replaces the creation intent as the authority.
    pub fn confirm(self) -> ProjectResult<()> {
        fs::remove_file(&self.intent)
            .map_err(|error| lane_err(format!("Cannot retire managed writer intent: {error}")))?;
        let parent = self.intent.parent().expect("integration intent has parent");
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|error| lane_err(format!("Cannot sync integration writer directory: {error}")))
    }
}
