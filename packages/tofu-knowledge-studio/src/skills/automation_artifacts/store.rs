//! Publish immutable package bytes to a private owner/tenant scope.
//! Acceptance and activation belong to the automation storage transaction.

use super::*;
use crate::skills::automation_records::credential_scope;
use rustix::fs::{open, openat, renameat_with, statvfs, Mode, OFlags, RenameFlags, CWD};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub struct FrozenSkillArtifact {
    pub content_root: PathBuf,
    pub descriptor: Value,
}

impl FrozenSkillArtifact {
    /// Return exact UTF-8 package members and the seal metadata for binary members.
    pub fn model_material(&self) -> StudioResult<Value> {
        let error = || StudioError::installer_error("A frozen skill member differs from its seal");
        let files = self.descriptor["seal"]["files"]
            .as_object()
            .ok_or_else(error)?;
        let directory = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = open(&self.content_root, directory, Mode::empty()).map_err(|_| error())?;
        let mut members = serde_json::Map::new();
        for (relative, seal) in files {
            let size = seal["size"]
                .as_u64()
                .filter(|size| *size <= DEFAULT_MAX_BYTES)
                .ok_or_else(error)?;
            let mut parts = relative
                .split('/')
                .try_fold(Vec::new(), |mut parts, part| {
                    if matches!(part, "" | "." | "..") {
                        return Err(error());
                    }
                    parts.push(part);
                    Ok(parts)
                })?;
            let name = parts.pop().ok_or_else(error)?;
            let mut parent = root.try_clone().map_err(|_| error())?;
            for part in parts {
                parent = openat(&parent, part, directory, Mode::empty()).map_err(|_| error())?;
            }
            let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = openat(&parent, name, flags, Mode::empty()).map_err(|_| error())?;
            let file = File::from(fd);
            if !file
                .metadata()
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == size)
            {
                return Err(error());
            }
            let mut bytes = Vec::new();
            file.take(size + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| error())?;
            if bytes.len() as u64 != size
                || seal["sha256"] != format!("{:x}", Sha256::digest(&bytes))
            {
                return Err(error());
            }
            let member = match String::from_utf8(bytes) {
                Ok(content) if !content.contains('\0') => Value::String(content),
                _ => seal.clone(),
            };
            members.insert(relative.clone(), member);
        }
        if members.get("SKILL.md").and_then(Value::as_str).is_none() {
            return Err(error());
        }
        Ok(Value::Object(members))
    }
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
        assert_eq!(
            first.model_material().unwrap()["reference.txt"],
            std::str::from_utf8(reference).unwrap(),
        );
        let scope_directory = first.content_root.parent().unwrap().parent().unwrap();
        assert_eq!(fs::read_dir(scope_directory).unwrap().count(), 1);
        let wrong_owner = store.verified(20, Some("design"), digest).err().unwrap();
        assert_eq!(wrong_owner.error_type, "OSError");
        let wrong_tenant = store.verified(19, Some("review"), digest).err().unwrap();
        assert_eq!(wrong_tenant.error_type, "OSError");
        assert_eq!(
            store
                .verified(19, Some("design"), digest)
                .unwrap()
                .descriptor,
            first.descriptor
        );
        fs::write(
            first.content_root.join("reference.txt"),
            b"Distinct reference data\n",
        )
        .unwrap();
        let mat_err = first.model_material().unwrap_err();
        assert_eq!(mat_err.error_type, "InstallerError");
        assert_eq!(
            mat_err.message,
            "A frozen skill member differs from its seal"
        );
        let ver_err = store.verified(19, Some("design"), digest).err().unwrap();
        assert_eq!(ver_err.error_type, "InstallerError");
        assert_eq!(ver_err.message, "Frozen package bytes differ");
        let promo_err = store
            .promote(19, Some("design"), &source, &seal)
            .err()
            .unwrap();
        assert_eq!(promo_err.error_type, "InstallerError");
        assert_eq!(promo_err.message, "Frozen package bytes differ");
        fs::write(source.join("SKILL.md"), b"Missing skill metadata").unwrap();
        let invalid = skill_package_seal(&source, true, DEFAULT_MAX_BYTES).unwrap();
        let invalid_err = store
            .promote(19, Some("design"), &source, &invalid)
            .err()
            .unwrap();
        assert_eq!(invalid_err.error_type, "InstallerError");
        assert_eq!(
            invalid_err.message,
            "SKILL.md frontmatter missing required key: name"
        );
        // Temporary staging directory must have been cleaned up on promotion failure.
        assert_eq!(fs::read_dir(scope_directory).unwrap().count(), 1);
    }

    #[test]
    fn store_enforces_root_bounds_space_headroom_and_binary_member_sealing() {
        let rel_err =
            SkillArtifactStore::open(PathBuf::from("relative/root"), DEFAULT_MAX_BYTES, 0)
                .err()
                .unwrap();
        assert_eq!(rel_err.error_type, "ValueError");
        assert_eq!(rel_err.message, "Skill artifact root must be absolute");

        let temporary = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("tofu-skill-store-{}", Uuid::new_v4().simple()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&temporary)
            .unwrap();
        let temporary = TemporaryStage(temporary);

        let zero_bound = SkillArtifactStore::open(temporary.0.join("zero"), 0, 0)
            .err()
            .unwrap();
        assert_eq!(zero_bound.error_type, "ValueError");
        assert_eq!(
            zero_bound.message,
            "Invalid skill artifact root or package bound"
        );

        let source = temporary.0.join("src");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            b"---\nname: bin-skill\ndescription: Binary member test.\n---\nRun.\n",
        )
        .unwrap();
        fs::write(source.join("blob.bin"), [0x00, 0xFF, 0xFE, 0x01]).unwrap();
        let seal = skill_package_seal(&source, true, DEFAULT_MAX_BYTES).unwrap();

        // Exhausted disk headroom refuses promotion before staging
        let tight_store =
            SkillArtifactStore::open(temporary.0.join("tight"), DEFAULT_MAX_BYTES, u64::MAX)
                .unwrap();
        let space_err = tight_store
            .promote(1, Some("t"), &source, &seal)
            .err()
            .unwrap();
        assert_eq!(space_err.error_type, "OSError");
        assert_eq!(
            space_err.message,
            "Skill artifact volume headroom is insufficient"
        );

        // Invalid owner / empty tenant rejected
        let store = SkillArtifactStore::open(temporary.0.join("ok"), DEFAULT_MAX_BYTES, 0).unwrap();
        let bad_owner = store.promote(0, Some("t"), &source, &seal).err().unwrap();
        assert_eq!(bad_owner.error_type, "ValueError");
        assert_eq!(bad_owner.message, "Invalid owned skill artifact scope");
        let bad_tenant = store.promote(1, Some(""), &source, &seal).err().unwrap();
        assert_eq!(bad_tenant.error_type, "ValueError");
        assert_eq!(bad_tenant.message, "Invalid owned skill artifact scope");

        // Mismatched expected seal rejected cleanly
        let mut wrong_seal = seal.clone();
        wrong_seal["total_bytes"] = json!(999);
        let seal_err = store.promote(1, None, &source, &wrong_seal).err().unwrap();
        assert_eq!(seal_err.error_type, "InstallerError");
        assert_eq!(seal_err.message, "Staged package seal differs");

        // Valid promotion returns UTF-8 text for SKILL.md and seal metadata object for binary blob
        let frozen = store.promote(1, None, &source, &seal).unwrap();
        let mat = frozen.model_material().unwrap();
        assert!(mat["SKILL.md"].as_str().unwrap().contains("bin-skill"));
        assert_eq!(mat["blob.bin"]["size"], 4);
        assert_eq!(
            mat["blob.bin"]["sha256"],
            seal["files"]["blob.bin"]["sha256"]
        );
    }
}
