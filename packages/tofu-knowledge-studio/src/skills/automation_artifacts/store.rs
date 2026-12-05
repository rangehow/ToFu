//! Publish immutable package bytes to a private owner/tenant scope.
//! Acceptance and activation belong to the automation storage transaction.

use super::*;
use crate::skills::automation_records::credential_scope;
use rustix::fs::{open, renameat_with, statvfs, Mode, OFlags, RenameFlags, CWD};
use rustix::io::Errno;
use uuid::Uuid;

pub struct FrozenSkillArtifact {
    pub content_root: PathBuf,
    pub descriptor: Value,
}

pub struct SkillArtifactStore {
    root: PathBuf,
    maximum_package_bytes: u64,
    reserved_free_bytes: u64,
}

impl SkillArtifactStore {
    pub fn open(
        root: PathBuf,
        maximum_package_bytes: u64,
        reserved_free_bytes: u64,
    ) -> StudioResult<Self> {
        let parent = root.parent().filter(|p| p.is_absolute());
        let Some(parent) = parent else {
            return Err(StudioError::value_error(
                "Skill artifact root must be absolute",
            ));
        };
        if parent.canonicalize().ok().as_deref() != Some(parent)
            || root.file_name().is_none()
            || root.to_str().is_none()
            || !(1..=DEFAULT_MAX_BYTES).contains(&maximum_package_bytes)
        {
            return Err(StudioError::value_error(
                "Invalid skill artifact root or package bound",
            ));
        }
        ensure_private(&root, true)?;
        sync_directory(parent)?;
        Ok(Self {
            root,
            maximum_package_bytes,
            reserved_free_bytes,
        })
    }

    pub fn verified(
        &self,
        owner: i64,
        tenant: Option<&str>,
        digest: &str,
    ) -> StudioResult<FrozenSkillArtifact> {
        let scope = self.scope(owner, tenant, false)?;
        read_verified(&scope, owner, tenant, digest)
    }

    pub fn promote(
        &self,
        owner: i64,
        tenant: Option<&str>,
        source: &Path,
        expected_seal: &Value,
    ) -> StudioResult<FrozenSkillArtifact> {
        let scope = self.scope(owner, tenant, true)?;
        let source = source
            .to_str()
            .ok_or_else(|| StudioError::value_error("Invalid skill package path"))?;
        let seal = skill_package_seal(Path::new(source), true, self.maximum_package_bytes)?;
        if &seal != expected_seal {
            return Err(StudioError::installer_error("Staged package seal differs"));
        }
        let digest = seal["content_sha256"]
            .as_str()
            .filter(|digest| HEX_64_RE.is_match(digest))
            .ok_or_else(|| StudioError::installer_error("Invalid skill package digest"))?;
        let destination = scope.join(digest);
        match fs::symlink_metadata(&destination) {
            Ok(_) => return durable_existing(&scope, owner, tenant, digest),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(StudioError::os_error(error.to_string())),
        }

        let package_bytes = seal["total_bytes"]
            .as_u64()
            .ok_or_else(|| StudioError::installer_error("Invalid skill package size"))?;
        self.require_space(&scope, package_bytes)?;
        let stage = scope.join(format!(".staging-{}", Uuid::new_v4().simple()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&stage)
            .map_err(|error| StudioError::os_error(error.to_string()))?;
        let stage = TemporaryStage(stage);
        let prepared = checked(op_stage_promotion(&json!({
            "source_dir":source,"stage_dir":stage.0,
            "seal":seal,"owner_id":owner,"tenant_id":tenant,
        }))?)?;
        crate::skills::installer::validate_skill_md(&stage.0.join("content/SKILL.md"))?;
        let directories = prepared["directories_to_sync"].as_array().ok_or_else(|| {
            StudioError::installer_error("Missing skill artifact staging receipt")
        })?;
        for directory in directories {
            let directory = directory
                .as_str()
                .ok_or_else(|| StudioError::installer_error("Invalid staged skill directory"))?;
            sync_directory(Path::new(directory))?;
        }
        sync_directory(&stage.0)?;
        self.require_space(&scope, 0)?;
        match renameat_with(CWD, &stage.0, CWD, &destination, RenameFlags::NOREPLACE) {
            Ok(()) => sync_directory(&scope)?,
            Err(Errno::EXIST) => return durable_existing(&scope, owner, tenant, digest),
            Err(error) => return Err(StudioError::os_error(error.to_string())),
        }
        Ok(FrozenSkillArtifact {
            content_root: destination.join("content"),
            descriptor: prepared["descriptor"].clone(),
        })
    }

    fn scope(&self, owner: i64, tenant: Option<&str>, create: bool) -> StudioResult<PathBuf> {
        if owner <= 0
            || tenant.is_some_and(|tenant| tenant.is_empty() || tenant.chars().count() > 256)
        {
            return Err(StudioError::value_error(
                "Invalid owned skill artifact scope",
            ));
        }
        ensure_private(&self.root, false)?;
        let key = credential_scope(
            "tofu.mtskills-credential-scope/v1",
            owner,
            tenant.unwrap_or_default(),
        );
        let scope = self.root.join(key);
        ensure_private(&scope, create)?;
        if create {
            sync_directory(&self.root)?;
        }
        Ok(scope)
    }

    fn require_space(&self, scope: &Path, additional_bytes: u64) -> StudioResult<()> {
        let volume = statvfs(scope).map_err(|error| StudioError::os_error(error.to_string()))?;
        if volume.f_bavail.saturating_mul(volume.f_frsize)
            < self.reserved_free_bytes.saturating_add(additional_bytes)
        {
            return Err(StudioError::os_error(
                "Skill artifact volume headroom is insufficient",
            ));
        }
        Ok(())
    }
}

fn checked(result: Value) -> StudioResult<Value> {
    if result["ok"] == true {
        return Ok(result);
    }
    Err(StudioError::installer_error(
        result["message"]
            .as_str()
            .unwrap_or("Skill artifact integrity check failed"),
    ))
}

fn read_verified(
    scope: &Path,
    owner: i64,
    tenant: Option<&str>,
    digest: &str,
) -> StudioResult<FrozenSkillArtifact> {
    let receipt = checked(op_read_verified(&json!({
        "scope_dir":scope,"owner_id":owner,"tenant_id":tenant,"digest":digest,
    }))?)?;
    let content_root = receipt["content_dir"]
        .as_str()
        .ok_or_else(|| StudioError::installer_error("Invalid skill artifact read receipt"))?;
    crate::skills::installer::validate_skill_md(&Path::new(content_root).join("SKILL.md"))?;
    Ok(FrozenSkillArtifact {
        content_root: PathBuf::from(content_root),
        descriptor: receipt["descriptor"].clone(),
    })
}

fn durable_existing(
    scope: &Path,
    owner: i64,
    tenant: Option<&str>,
    digest: &str,
) -> StudioResult<FrozenSkillArtifact> {
    let artifact = read_verified(scope, owner, tenant, digest)?;
    sync_directory(&scope.join(digest))?;
    sync_directory(scope)?;
    Ok(artifact)
}

fn ensure_private(path: &Path, create: bool) -> StudioResult<()> {
    checked(op_check_dir(&json!({"path":path,"create":create}))?)?;
    Ok(())
}

fn sync_directory(path: &Path) -> StudioResult<()> {
    let directory = open(
        path,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| StudioError::os_error(error.to_string()))?;
    File::from(directory)
        .sync_all()
        .map_err(|error| StudioError::os_error(error.to_string()))
}

struct TemporaryStage(PathBuf);

impl Drop for TemporaryStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn concurrent_promoters_reuse_only_an_exact_private_owned_package() {
        let temporary = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("tofu-skill-artifact-{}", Uuid::new_v4().simple()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&temporary)
            .unwrap();
        let temporary = TemporaryStage(temporary);
        let source = temporary.0.join("source");
        fs::create_dir(&source).unwrap();
        let guide =
            b"---\nname: frozen-fixture\ndescription: An owned fixture.\n---\nRead the artifact.\n";
        let reference = b"Complete reference data\n";
        fs::write(source.join("SKILL.md"), guide).unwrap();
        fs::write(source.join("reference.txt"), reference).unwrap();
        let seal = skill_package_seal(&source, true, DEFAULT_MAX_BYTES).unwrap();
        assert_eq!(seal["total_bytes"], (guide.len() + reference.len()) as u64);
        let digest = seal["content_sha256"].as_str().unwrap();
        let store =
            SkillArtifactStore::open(temporary.0.join("artifacts"), DEFAULT_MAX_BYTES, 0).unwrap();
        let barrier = Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let promote = || {
                barrier.wait();
                store.promote(19, Some("design"), &source, &seal).unwrap()
            };
            let first = scope.spawn(promote);
            let second = scope.spawn(promote);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(first.descriptor, second.descriptor);
        assert_eq!(first.content_root, second.content_root);
        assert_eq!(
            fs::read(first.content_root.join("reference.txt")).unwrap(),
            reference
        );
        let scope_directory = first.content_root.parent().unwrap().parent().unwrap();
        assert_eq!(fs::read_dir(scope_directory).unwrap().count(), 1);
        assert!(store.verified(20, Some("design"), digest).is_err());
        assert!(store.verified(19, Some("review"), digest).is_err());
        assert_eq!(
            store
                .verified(19, Some("design"), digest)
                .unwrap()
                .descriptor,
            first.descriptor
        );
        fs::write(
            first.content_root.join("reference.txt"),
            b"Different bytes\n",
        )
        .unwrap();
        assert!(store.verified(19, Some("design"), digest).is_err());
        assert!(store.promote(19, Some("design"), &source, &seal).is_err());
        fs::write(source.join("SKILL.md"), b"Missing skill metadata").unwrap();
        let invalid = skill_package_seal(&source, true, DEFAULT_MAX_BYTES).unwrap();
        assert!(store
            .promote(19, Some("design"), &source, &invalid)
            .is_err());
        assert_eq!(fs::read_dir(scope_directory).unwrap().count(), 1);
    }
}
