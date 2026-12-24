//! Private frozen skill artifact verification and durable staging (pure-Rust FS).

#[cfg(target_os = "linux")]
mod store;
#[cfg(target_os = "linux")]
pub use store::{FrozenSkillArtifact, SkillArtifactStore};

use crate::error::{StudioError, StudioResult};
#[cfg(unix)]
use crate::skills::installer::resolve_current_uid;
use crate::skills::installer::{
    open_regular_file_nofollow, read_bounded_bytes, skill_package_seal, DEFAULT_MAX_BYTES,
};
use crate::skills::to_sorted_python_json;
use crate::util::opt_str;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
#[cfg(any(target_os = "linux", test))]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const COPY_CHUNK_BYTES: usize = 65_536;

static HEX_64_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid HEX_64_RE"));

enum DirCheckError {
    Os(std::io::Error),
    NotPrivate,
}

fn check_private_dir(
    path: &Path,
    create: bool,
    current_uid: Option<u32>,
) -> Result<(), DirCheckError> {
    if create {
        #[cfg(unix)]
        let res = fs::DirBuilder::new().mode(0o700).create(path);
        #[cfg(not(unix))]
        let res = fs::create_dir(path);
        if let Err(e) = res {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(DirCheckError::Os(e));
            }
        }
    }
    let meta = fs::symlink_metadata(path).map_err(DirCheckError::Os)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(DirCheckError::NotPrivate);
    }
    #[cfg(unix)]
    {
        let Some(uid) = current_uid else {
            return Err(DirCheckError::NotPrivate);
        };
        if meta.uid() != uid || (meta.mode() & 0o077) != 0 {
            return Err(DirCheckError::NotPrivate);
        }
    }
    #[cfg(not(unix))]
    let _ = current_uid;
    Ok(())
}

fn auto_err(code: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "code": code,
        "message": message,
    })
}

fn is_non_regular_or_symlink_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::InvalidInput {
        return true;
    }
    #[cfg(unix)]
    if rustix::io::Errno::from_io_error(err) == Some(rustix::io::Errno::LOOP) {
        return true;
    }
    false
}

fn is_safe_staged_relative_path(relative: &str) -> bool {
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.ends_with('/')
        || relative.contains('\\')
        || relative.contains('\0')
    {
        return false;
    }
    if relative
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return false;
    }
    let mut has_component = false;
    for comp in Path::new(relative).components() {
        if !matches!(comp, Component::Normal(_)) {
            return false;
        }
        has_component = true;
    }
    has_component
}

fn package_size_exceeded_error(max_bytes: u64) -> StudioError {
    StudioError::installer_error(format!(
        "Package exceeds {} MiB unpacked",
        max_bytes / (1024 * 1024)
    ))
}

fn copy_bounded_file<R: Read, W: Write>(
    incoming: &mut R,
    outgoing: &mut W,
    buf: &mut [u8],
    total_bytes: &mut u64,
    max_bytes: u64,
) -> StudioResult<()> {
    loop {
        let n = incoming
            .read(buf)
            .map_err(|e| StudioError::os_error(format!("Cannot read staged source file: {e}")))?;
        if n == 0 {
            return Ok(());
        }
        *total_bytes = total_bytes.saturating_add(n as u64);
        if *total_bytes > max_bytes {
            return Err(package_size_exceeded_error(max_bytes));
        }
        outgoing.write_all(&buf[..n]).map_err(|e| {
            StudioError::os_error(format!("Cannot write frozen artifact file: {e}"))
        })?;
    }
}

struct StagedCleanup<'a> {
    content: &'a Path,
    manifest: PathBuf,
    armed: bool,
}

impl Drop for StagedCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(self.content);
            let _ = fs::remove_file(&self.manifest);
        }
    }
}

pub fn op_check_dir(payload: &Value) -> StudioResult<Value> {
    let path_str = opt_str(payload, "path").unwrap_or("");
    let create = payload
        .get("create")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    #[cfg(unix)]
    let uid = resolve_current_uid(payload);
    #[cfg(not(unix))]
    let uid = None;

    match check_private_dir(Path::new(path_str), create, uid) {
        Ok(()) => Ok(json!({"ok": true})),
        Err(DirCheckError::NotPrivate) => Ok(auto_err(
            "skills_artifact_storage",
            "Skill artifact directory is not private",
        )),
        Err(DirCheckError::Os(e)) => Err(StudioError::os_error(format!(
            "artifact directory check failed for {path_str}: {e}"
        ))),
    }
}

pub fn op_read_verified(payload: &Value) -> StudioResult<Value> {
    let scope_dir = opt_str(payload, "scope_dir").unwrap_or("");
    let Some(digest) = payload.get("digest").and_then(Value::as_str) else {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Invalid frozen content identity",
        ));
    };
    if !HEX_64_RE.is_match(digest) {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Invalid frozen content identity",
        ));
    }
    let owner_id = payload.get("owner_id").cloned().unwrap_or(Value::Null);
    let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
    #[cfg(unix)]
    let uid = resolve_current_uid(payload);
    #[cfg(not(unix))]
    let uid = None;

    let directory = Path::new(scope_dir).join(digest);
    let content_dir = directory.join("content");

    for dir in [&directory, &content_dir] {
        match check_private_dir(dir, false, uid) {
            Ok(()) => {}
            Err(DirCheckError::NotPrivate) => {
                return Ok(auto_err(
                    "skills_artifact_storage",
                    "Skill artifact directory is not private",
                ));
            }
            Err(DirCheckError::Os(e)) => {
                return Err(StudioError::os_error(format!(
                    "artifact directory unavailable: {e}"
                )));
            }
        }
    }

    let manifest_path = directory.join("seal.json");
    let (manifest_file, info) = match open_regular_file_nofollow(&manifest_path) {
        Ok(pair) => pair,
        Err(e) if is_non_regular_or_symlink_error(&e) => {
            return Ok(auto_err(
                "skills_artifact_integrity",
                "Frozen manifest is unavailable",
            ));
        }
        Err(e) => {
            return Err(StudioError::os_error(format!("seal.json unavailable: {e}")));
        }
    };
    let manifest_ok = info.is_file() && info.len() <= MAX_MANIFEST_BYTES && {
        #[cfg(unix)]
        {
            uid.is_some_and(|u| info.uid() == u) && (info.mode() & 0o077) == 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if !manifest_ok {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Frozen manifest is unavailable",
        ));
    }

    let raw_bytes = match read_bounded_bytes(manifest_file, MAX_MANIFEST_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Ok(auto_err(
                "skills_artifact_integrity",
                "Frozen manifest is unavailable",
            ));
        }
        Err(_) => {
            return Ok(auto_err(
                "skills_artifact_integrity",
                "Frozen package verification failed",
            ));
        }
    };
    let raw_manifest = match String::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(_) => {
            return Ok(auto_err(
                "skills_artifact_integrity",
                "Frozen package verification failed",
            ));
        }
    };
    let descriptor: Value = match serde_json::from_str(&raw_manifest) {
        Ok(v) => v,
        Err(_) => {
            return Ok(auto_err(
                "skills_artifact_integrity",
                "Frozen package verification failed",
            ));
        }
    };
    let seal = match skill_package_seal(&content_dir, true, DEFAULT_MAX_BYTES) {
        Ok(s) => s,
        Err(_) => {
            return Ok(auto_err(
                "skills_artifact_integrity",
                "Frozen package verification failed",
            ));
        }
    };

    let expected = json!({
        "contract": "tofu.skill-artifact/v1",
        "ownerId": owner_id,
        "tenantId": tenant_id,
        "seal": seal,
    });
    if descriptor != expected || seal.get("content_sha256").and_then(Value::as_str) != Some(digest)
    {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Frozen package bytes differ",
        ));
    }

    Ok(json!({
        "ok": true,
        "content_dir": content_dir.to_string_lossy().into_owned(),
        "descriptor": descriptor,
    }))
}

pub fn op_stage_promotion(payload: &Value) -> StudioResult<Value> {
    let source_dir = Path::new(opt_str(payload, "source_dir").unwrap_or(""));
    let stage_dir = Path::new(opt_str(payload, "stage_dir").unwrap_or(""));
    let seal = payload.get("seal").cloned().unwrap_or(Value::Null);
    let owner_id = payload.get("owner_id").cloned().unwrap_or(Value::Null);
    let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
    #[cfg(unix)]
    let uid = resolve_current_uid(payload);
    #[cfg(not(unix))]
    let uid = None;

    match check_private_dir(stage_dir, false, uid) {
        Ok(()) => {}
        Err(DirCheckError::NotPrivate) => {
            return Ok(auto_err(
                "skills_artifact_storage",
                "Skill artifact directory is not private",
            ));
        }
        Err(DirCheckError::Os(e)) => {
            return Err(StudioError::os_error(format!(
                "stage directory unavailable: {e}"
            )));
        }
    }

    let Some(files_map) = seal.get("files").and_then(Value::as_object) else {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Staged package seal or bound differs",
        ));
    };
    if files_map
        .keys()
        .any(|relative| !is_safe_staged_relative_path(relative))
    {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Staged package contains an invalid relative path",
        ));
    }

    let content = stage_dir.join("content");
    #[cfg(unix)]
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&content)
        .map_err(|e| StudioError::os_error(format!("Cannot create content dir: {e}")))?;
    #[cfg(not(unix))]
    fs::create_dir(&content)
        .map_err(|e| StudioError::os_error(format!("Cannot create content dir: {e}")))?;
    let mut cleanup = StagedCleanup {
        content: &content,
        manifest: stage_dir.join("seal.json"),
        armed: true,
    };

    let mut directories: HashSet<PathBuf> = HashSet::new();
    directories.insert(content.clone());

    let mut buf = [0u8; COPY_CHUNK_BYTES];
    let mut total_bytes: u64 = 0;
    for relative in files_map.keys() {
        let mut target = content.clone();
        let mut incoming_path = source_dir.to_path_buf();
        for part in relative.split('/') {
            target.push(part);
            incoming_path.push(part);
        }
        let (mut incoming, incoming_meta) = open_regular_file_nofollow(&incoming_path)
            .map_err(|e| StudioError::os_error(format!("Cannot open staged source file: {e}")))?;
        if total_bytes.saturating_add(incoming_meta.len()) > DEFAULT_MAX_BYTES {
            return Err(package_size_exceeded_error(DEFAULT_MAX_BYTES));
        }
        if let Some(parent) = target.parent() {
            #[cfg(unix)]
            {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .map_err(|e| {
                        StudioError::os_error(format!("Cannot create artifact subdir: {e}"))
                    })?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(parent).map_err(|e| {
                    StudioError::os_error(format!("Cannot create artifact subdir: {e}"))
                })?;
            }
            let mut cur = Some(parent);
            while let Some(p) = cur {
                if p == stage_dir {
                    break;
                }
                #[cfg(unix)]
                fs::set_permissions(p, fs::Permissions::from_mode(0o700)).map_err(|e| {
                    StudioError::os_error(format!("Cannot chmod artifact subdir: {e}"))
                })?;
                directories.insert(p.to_path_buf());
                cur = p.parent();
            }
        }

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut outgoing = opts.open(&target).map_err(|e| {
            StudioError::os_error(format!("Cannot create frozen artifact file: {e}"))
        })?;
        copy_bounded_file(
            &mut incoming,
            &mut outgoing,
            &mut buf,
            &mut total_bytes,
            DEFAULT_MAX_BYTES,
        )?;
        outgoing
            .flush()
            .and_then(|()| outgoing.sync_all())
            .map_err(|e| StudioError::os_error(format!("Cannot sync frozen artifact file: {e}")))?;
    }

    let copied = skill_package_seal(&content, true, DEFAULT_MAX_BYTES)?;
    if copied != seal {
        return Ok(auto_err(
            "skills_artifact_integrity",
            "Staged content changed during promotion",
        ));
    }

    let descriptor = json!({
        "contract": "tofu.skill-artifact/v1",
        "ownerId": owner_id,
        "tenantId": tenant_id,
        "seal": seal,
    });
    let manifest_text = to_sorted_python_json(&descriptor);
    let mut m_opts = OpenOptions::new();
    m_opts.write(true).create_new(true);
    #[cfg(unix)]
    m_opts.mode(0o600);
    let mut manifest_file = m_opts
        .open(stage_dir.join("seal.json"))
        .map_err(|e| StudioError::os_error(format!("Cannot create seal.json: {e}")))?;
    manifest_file
        .write_all(manifest_text.as_bytes())
        .and_then(|()| manifest_file.flush())
        .and_then(|()| manifest_file.sync_all())
        .map_err(|e| StudioError::os_error(format!("Cannot sync seal.json: {e}")))?;

    let mut dirs_sorted: Vec<PathBuf> = directories.into_iter().collect();
    dirs_sorted.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    let dirs_json: Vec<Value> = dirs_sorted
        .into_iter()
        .map(|p| Value::String(p.to_string_lossy().into_owned()))
        .collect();

    cleanup.armed = false;
    Ok(json!({
        "ok": true,
        "descriptor": descriptor,
        "directories_to_sync": dirs_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("{prefix}-{}", Uuid::new_v4().simple()));
            #[cfg(unix)]
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            #[cfg(not(unix))]
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn op_check_dir_enforces_private_ownership_permissions_and_symlink_denial() {
        let tmp = TempDir::new("tofu-art-checkdir");
        let created = tmp.0.join("private_dir");
        let res = op_check_dir(&json!({"path": created, "create": true})).unwrap();
        assert_eq!(res, json!({"ok": true}));
        assert!(created.is_dir());

        // Missing directory with create=false returns OsError
        let missing = tmp.0.join("does_not_exist");
        let err = op_check_dir(&json!({"path": missing, "create": false})).unwrap_err();
        assert_eq!(err.error_type, "OSError");
        assert!(err.message.contains("artifact directory check failed"));

        // Regular file is rejected as non-private directory
        let reg_file = tmp.0.join("file.txt");
        fs::write(&reg_file, b"not a dir").unwrap();
        let file_res = op_check_dir(&json!({"path": reg_file, "create": false})).unwrap();
        assert_eq!(file_res["ok"], false);
        assert_eq!(file_res["code"], "skills_artifact_storage");

        #[cfg(unix)]
        {
            // Group/world-readable dir is rejected
            let loose = tmp.0.join("loose_dir");
            fs::create_dir(&loose).unwrap();
            fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
            let loose_res = op_check_dir(&json!({"path": loose, "create": false})).unwrap();
            assert_eq!(loose_res["ok"], false);
            assert_eq!(loose_res["code"], "skills_artifact_storage");
            assert_eq!(
                loose_res["message"],
                "Skill artifact directory is not private"
            );

            // Symlink to private dir is rejected
            let link = tmp.0.join("link_dir");
            std::os::unix::fs::symlink(&created, &link).unwrap();
            let link_res = op_check_dir(&json!({"path": link, "create": false})).unwrap();
            assert_eq!(link_res["ok"], false);
            assert_eq!(link_res["code"], "skills_artifact_storage");

            // Mismatched UID is rejected
            let wrong_uid = op_check_dir(&json!({
                "path": created,
                "create": false,
                "current_uid": u32::MAX - 1
            }))
            .unwrap();
            assert_eq!(wrong_uid["ok"], false);
            assert_eq!(wrong_uid["code"], "skills_artifact_storage");
        }
    }

    #[test]
    fn op_stage_promotion_and_op_read_verified_roundtrip_and_tamper_refusal() {
        let tmp = TempDir::new("tofu-art-promo");
        let source = tmp.0.join("source");
        fs::create_dir_all(source.join("nested/deep")).unwrap();
        fs::write(
            source.join("SKILL.md"),
            b"---\nname: stage-test\ndescription: Artifact staging test\n---\nBody.\n",
        )
        .unwrap();
        fs::write(source.join("nested/deep/data.txt"), b"immutable-payload").unwrap();

        let seal = skill_package_seal(&source, true, DEFAULT_MAX_BYTES).unwrap();
        let digest = seal["content_sha256"].as_str().unwrap().to_owned();

        let scope_dir = tmp.0.join("scope");
        let stage_dir = scope_dir.join(&digest);
        #[cfg(unix)]
        {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&scope_dir)
                .unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&stage_dir)
                .unwrap();
        }
        #[cfg(not(unix))]
        fs::create_dir_all(&stage_dir).unwrap();

        let staged = op_stage_promotion(&json!({
            "source_dir": source,
            "stage_dir": stage_dir,
            "seal": seal,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(staged["ok"], true);
        assert_eq!(staged["descriptor"]["contract"], "tofu.skill-artifact/v1");
        assert_eq!(staged["descriptor"]["ownerId"], 7);
        assert_eq!(staged["descriptor"]["tenantId"], "acme");
        let dirs = staged["directories_to_sync"].as_array().unwrap();
        assert_eq!(dirs.len(), 3);
        assert!(dirs[0].as_str().unwrap().ends_with("nested/deep"));
        assert!(dirs[2].as_str().unwrap().ends_with("content"));

        // Verified read succeeds
        let verified = op_read_verified(&json!({
            "scope_dir": scope_dir,
            "digest": digest,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(verified["ok"], true);
        assert_eq!(verified["descriptor"], staged["descriptor"]);

        // Invalid digest format rejected
        let bad_digest = op_read_verified(&json!({
            "scope_dir": scope_dir,
            "digest": "not-a-sha256",
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(bad_digest["code"], "skills_artifact_integrity");
        assert_eq!(bad_digest["message"], "Invalid frozen content identity");

        // Wrong owner or tenant rejected
        let wrong_owner = op_read_verified(&json!({
            "scope_dir": scope_dir,
            "digest": digest,
            "owner_id": 8,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(wrong_owner["code"], "skills_artifact_integrity");
        assert_eq!(wrong_owner["message"], "Frozen package bytes differ");

        // World-readable seal.json rejected
        #[cfg(unix)]
        {
            let seal_path = stage_dir.join("seal.json");
            fs::set_permissions(&seal_path, fs::Permissions::from_mode(0o644)).unwrap();
            let loose_manifest = op_read_verified(&json!({
                "scope_dir": scope_dir,
                "digest": digest,
                "owner_id": 7,
                "tenant_id": "acme",
            }))
            .unwrap();
            assert_eq!(loose_manifest["code"], "skills_artifact_integrity");
            assert_eq!(loose_manifest["message"], "Frozen manifest is unavailable");
            fs::set_permissions(&seal_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        // Tampered frozen content rejected
        fs::write(stage_dir.join("content/nested/deep/data.txt"), b"tampered").unwrap();
        let tampered = op_read_verified(&json!({
            "scope_dir": scope_dir,
            "digest": digest,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(tampered["code"], "skills_artifact_integrity");
        assert_eq!(tampered["message"], "Frozen package bytes differ");

        // Corrupt seal.json rejected
        fs::write(stage_dir.join("seal.json"), b"{not valid json").unwrap();
        let corrupt = op_read_verified(&json!({
            "scope_dir": scope_dir,
            "digest": digest,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(corrupt["code"], "skills_artifact_integrity");
        assert_eq!(corrupt["message"], "Frozen package verification failed");

        // Stage promotion detects source tampered relative to seal
        fs::write(source.join("nested/deep/data.txt"), b"changed-before-copy").unwrap();
        let stage2 = tmp.0.join("stage_tamper");
        #[cfg(unix)]
        fs::DirBuilder::new().mode(0o700).create(&stage2).unwrap();
        #[cfg(not(unix))]
        fs::create_dir(&stage2).unwrap();
        let promo_mismatch = op_stage_promotion(&json!({
            "source_dir": source,
            "stage_dir": stage2,
            "seal": seal,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(promo_mismatch["code"], "skills_artifact_integrity");
        assert_eq!(
            promo_mismatch["message"],
            "Staged content changed during promotion"
        );

        // Stage promotion rejects missing seal.files map
        let stage3 = tmp.0.join("stage_no_files");
        #[cfg(unix)]
        fs::DirBuilder::new().mode(0o700).create(&stage3).unwrap();
        #[cfg(not(unix))]
        fs::create_dir(&stage3).unwrap();
        let no_files = op_stage_promotion(&json!({
            "source_dir": source,
            "stage_dir": stage3,
            "seal": {},
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(no_files["code"], "skills_artifact_integrity");
        assert_eq!(no_files["message"], "Staged package seal or bound differs");
    }

    fn make_private_dir(path: &Path) {
        #[cfg(unix)]
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        #[cfg(not(unix))]
        fs::create_dir(path).unwrap();
    }

    #[test]
    fn op_read_verified_rejects_symlink_loose_mode_and_oversized_manifest() {
        let tmp = TempDir::new("tofu-art-read-guards");
        let source = tmp.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            b"---\nname: guard-test\ndescription: Read guard test\n---\nBody.\n",
        )
        .unwrap();
        let seal = skill_package_seal(&source, true, DEFAULT_MAX_BYTES).unwrap();
        let digest = seal["content_sha256"].as_str().unwrap().to_owned();

        let scope_dir = tmp.0.join("scope");
        let stage_dir = scope_dir.join(&digest);
        make_private_dir(&scope_dir);
        make_private_dir(&stage_dir);

        let staged = op_stage_promotion(&json!({
            "source_dir": source,
            "stage_dir": stage_dir,
            "seal": seal,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(staged["ok"], true);

        let seal_path = stage_dir.join("seal.json");
        let seal_backup = tmp.0.join("real-seal.json");
        fs::copy(&seal_path, &seal_backup).unwrap();

        #[cfg(unix)]
        {
            fs::set_permissions(&seal_backup, fs::Permissions::from_mode(0o600)).unwrap();

            // Group-readable (0o640) and world-readable (0o644) manifests rejected via opened fd.
            for mode in [0o640u32, 0o644u32] {
                fs::set_permissions(&seal_path, fs::Permissions::from_mode(mode)).unwrap();
                let res = op_read_verified(&json!({
                    "scope_dir": scope_dir,
                    "digest": digest,
                    "owner_id": 7,
                    "tenant_id": "acme",
                }))
                .unwrap();
                assert_eq!(res["ok"], false);
                assert_eq!(res["code"], "skills_artifact_integrity");
                assert_eq!(res["message"], "Frozen manifest is unavailable");
            }

            // Symlinked manifest rejected even when target is private (0o600) and valid.
            fs::remove_file(&seal_path).unwrap();
            std::os::unix::fs::symlink(&seal_backup, &seal_path).unwrap();
            let sym_res = op_read_verified(&json!({
                "scope_dir": scope_dir,
                "digest": digest,
                "owner_id": 7,
                "tenant_id": "acme",
            }))
            .unwrap();
            assert_eq!(sym_res["ok"], false);
            assert_eq!(sym_res["code"], "skills_artifact_integrity");
            assert_eq!(sym_res["message"], "Frozen manifest is unavailable");
            fs::remove_file(&seal_path).unwrap();
        }
        #[cfg(not(unix))]
        fs::remove_file(&seal_path).unwrap();

        // Oversized (> MAX_MANIFEST_BYTES) manifest rejected.
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let oversized = opts.open(&seal_path).unwrap();
        oversized.set_len(MAX_MANIFEST_BYTES + 1).unwrap();
        drop(oversized);
        let big_res = op_read_verified(&json!({
            "scope_dir": scope_dir,
            "digest": digest,
            "owner_id": 7,
            "tenant_id": "acme",
        }))
        .unwrap();
        assert_eq!(big_res["ok"], false);
        assert_eq!(big_res["code"], "skills_artifact_integrity");
        assert_eq!(big_res["message"], "Frozen manifest is unavailable");
    }

    #[test]
    fn op_stage_promotion_rejects_traversal_symlinks_and_oversized_copies_without_leak() {
        let tmp = TempDir::new("tofu-art-stage-guards");
        let source = tmp.0.join("source");
        fs::create_dir_all(source.join("a")).unwrap();
        fs::write(source.join("a/b"), b"ok").unwrap();
        fs::write(tmp.0.join("escape"), b"outside-secret").unwrap();
        #[cfg(unix)]
        fs::write(source.join(r"a\b"), b"backslash").unwrap();

        for (idx, bad_rel) in [
            "",
            "/a/b",
            "a/b/",
            ".",
            "..",
            "../escape",
            "a//b",
            "a/./b",
            r"a\b",
            "a\0b",
        ]
        .into_iter()
        .enumerate()
        {
            let stage = tmp.0.join(format!("stage_bad_{idx}"));
            make_private_dir(&stage);
            let res = op_stage_promotion(&json!({
                "source_dir": source,
                "stage_dir": stage,
                "seal": { "files": { bad_rel: {} } },
                "owner_id": 1,
                "tenant_id": "t",
            }))
            .unwrap_or_else(|e| panic!("expected integrity auto_err for {bad_rel:?}, got {e}"));
            assert_eq!(res["ok"], false, "expected rejection for {bad_rel:?}");
            assert_eq!(res["code"], "skills_artifact_integrity", "{bad_rel:?}");
            assert_eq!(
                fs::read_dir(&stage).unwrap().count(),
                0,
                "staging dir leaked files for {bad_rel:?}"
            );
        }

        #[cfg(unix)]
        {
            let sym_stage = tmp.0.join("stage_sym");
            make_private_dir(&sym_stage);
            std::os::unix::fs::symlink(tmp.0.join("escape"), source.join("link.txt")).unwrap();
            let err = op_stage_promotion(&json!({
                "source_dir": source,
                "stage_dir": sym_stage,
                "seal": { "files": { "link.txt": {} } },
                "owner_id": 1,
                "tenant_id": "t",
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "OSError");
            assert!(err.message.starts_with("Cannot open staged source file:"));
            assert_eq!(
                fs::read_dir(&sym_stage).unwrap().count(),
                0,
                "staging dir leaked files after symlink rejection"
            );
        }

        // Cumulative bytes exceeding DEFAULT_MAX_BYTES rejected with no leftover staging files.
        let half_plus = (DEFAULT_MAX_BYTES / 2) + 1;
        File::create(source.join("part1.bin"))
            .unwrap()
            .set_len(half_plus)
            .unwrap();
        File::create(source.join("part2.bin"))
            .unwrap()
            .set_len(half_plus)
            .unwrap();
        let big_stage = tmp.0.join("stage_big");
        make_private_dir(&big_stage);
        let err = op_stage_promotion(&json!({
            "source_dir": source,
            "stage_dir": big_stage,
            "seal": { "files": { "part1.bin": {}, "part2.bin": {} } },
            "owner_id": 1,
            "tenant_id": "t",
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "InstallerError");
        assert!(err.message.contains("exceeds"));
        assert_eq!(
            fs::read_dir(&big_stage).unwrap().count(),
            0,
            "staging dir leaked files after byte-bound overflow"
        );

        // Single-file overflow (> DEFAULT_MAX_BYTES) also cleans up staging dir.
        File::create(source.join("huge.bin"))
            .unwrap()
            .set_len(DEFAULT_MAX_BYTES + 1)
            .unwrap();
        let huge_stage = tmp.0.join("stage_huge");
        make_private_dir(&huge_stage);
        let huge_err = op_stage_promotion(&json!({
            "source_dir": source,
            "stage_dir": huge_stage,
            "seal": { "files": { "huge.bin": {} } },
            "owner_id": 1,
            "tenant_id": "t",
        }))
        .unwrap_err();
        assert_eq!(huge_err.error_type, "InstallerError");
        assert_eq!(fs::read_dir(&huge_stage).unwrap().count(), 0);

        // Streaming copy helper enforces cumulative cap even if a file grows after fstat.
        let mut buf = [0u8; 4];
        let mut total = 0u64;
        let mut out = Vec::new();
        copy_bounded_file(&mut &b"123456"[..], &mut out, &mut buf, &mut total, 10).unwrap();
        assert_eq!(total, 6);
        assert_eq!(out, b"123456");
        let stream_err =
            copy_bounded_file(&mut &b"78901"[..], &mut out, &mut buf, &mut total, 10).unwrap_err();
        assert_eq!(stream_err.error_type, "InstallerError");
        assert_eq!(out, b"1234567890");
    }
}
