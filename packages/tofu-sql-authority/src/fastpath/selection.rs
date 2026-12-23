//! Explicit opt-in admission and fail-closed front/shadow reconciliation.
use super::{storage, SHADOW_DIRNAME};
use crate::error::{OpResult, StorageError};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self as stdio, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use storage::{appended, io, load, sync_dir, write_json};

pub struct Selection {
    pub path: PathBuf,
    pub active: bool,
    pub reason: String,
    pub mode: String,
    pub benchmark: Value,
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default().trim().to_owned()
}

#[cfg(unix)]
fn current_uid() -> stdio::Result<u32> {
    crate::platform::current_user_tag()
        .parse::<u32>()
        .map_err(|_| stdio::Error::new(stdio::ErrorKind::PermissionDenied, "invalid current uid"))
}

fn is_regular_file_nofollow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn reject_symlink_if_present(path: &Path) -> OpResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(StorageError::new(
            "database_integrity",
            format!("refusing symlinked fastpath entry: {}", path.display()),
        )
        .into()),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == stdio::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io(err)),
    }
}

fn open_verified_dir(dir: &Path, require_private_mode: bool) -> stdio::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_dir() {
            return Err(stdio::Error::new(stdio::ErrorKind::PermissionDenied, "fastpath candidate is not a directory"));
        }
        if meta.uid() != current_uid()? {
            return Err(stdio::Error::new(
                stdio::ErrorKind::PermissionDenied,
                "fastpath candidate is not owned by the current user",
            ));
        }
        if require_private_mode && meta.mode() & 0o077 != 0 {
            return Err(stdio::Error::new(
                stdio::ErrorKind::PermissionDenied,
                "fastpath candidate directory is group or world accessible",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = require_private_mode;
        let meta = fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(stdio::Error::new(stdio::ErrorKind::PermissionDenied, "fastpath candidate is not a directory"));
        }
        OpenOptions::new().read(true).open(dir)
    }
}

fn verify_private_dir(dir: &Path) -> stdio::Result<File> {
    open_verified_dir(dir, true)
}

fn ensure_private_dir(dir: &Path, create_parents: bool) -> stdio::Result<File> {
    if create_parents {
        if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            let mut parent_builder = fs::DirBuilder::new();
            parent_builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut parent_builder, 0o700);
            parent_builder.create(parent)?;
        }
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let created = match builder.create(dir) {
        Ok(()) => true,
        Err(err) if err.kind() == stdio::ErrorKind::AlreadyExists => false,
        Err(err) => return Err(err),
    };
    let file = verify_private_dir(dir)?;
    #[cfg(unix)]
    if created {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = created;
    Ok(file)
}

fn candidate_dirs(data_dir: &Path) -> OpResult<Vec<(PathBuf, bool)>> {
    let explicit = env("TOFU_STORAGE_FASTPATH_DIR");
    let mut candidates = Vec::new();
    if !explicit.is_empty() {
        candidates.push((PathBuf::from(&explicit), false));
    } else {
        let canonical = fs::canonicalize(data_dir).map_err(io)?;
        let key = hex::encode(Sha256::digest(canonical.to_string_lossy().as_bytes()))[..12].to_owned();
        let state = env("XDG_STATE_HOME");
        let home = env("HOME");
        if !state.is_empty() {
            candidates.push((PathBuf::from(state).join("tofu-fastpath").join(&key), false));
        } else if !home.is_empty() && home != "/" {
            candidates.push((PathBuf::from(home).join(".local/state/tofu-fastpath").join(&key), false));
        }
        candidates.push((
            std::env::temp_dir().join(format!("tofu-fastpath-{}-{key}", crate::platform::current_user_tag())),
            true,
        ));
    }
    Ok(candidates)
}

pub fn local_front_matches_shadow(local_db: &Path, data_dir: &Path) -> OpResult<bool> {
    if local_db.file_name().and_then(|n| n.to_str()) != Some("tofu.db") || !is_regular_file_nofollow(local_db) {
        return Ok(false);
    }
    let Some(local_dir) = local_db.parent() else {
        return Ok(false);
    };
    let shadow_dir = data_dir.join(SHADOW_DIRNAME);
    let Some(local_manifest) = load(&local_dir.join("tofu-fastpath.json"))? else {
        return Ok(false);
    };
    let Some(shadow_manifest) = load(&shadow_dir.join("manifest.json"))? else {
        return Ok(false);
    };
    let local_uuid = local_manifest["authority_uuid"].as_str().unwrap_or("");
    let shadow_uuid = shadow_manifest["authority_uuid"].as_str().unwrap_or("");
    if local_uuid.is_empty() || local_uuid != shadow_uuid {
        return Ok(false);
    }
    let recorded_shadow = local_manifest["shadow_dir"].as_str().unwrap_or("").trim();
    if recorded_shadow.is_empty() {
        return Ok(false);
    }
    let (Ok(recorded_canonical), Ok(shadow_canonical)) =
        (fs::canonicalize(recorded_shadow), fs::canonicalize(&shadow_dir))
    else {
        return Ok(false);
    };
    Ok(recorded_canonical == shadow_canonical)
}

pub fn matching_local_fronts(data_dir: &Path) -> OpResult<Vec<PathBuf>> {
    let mut matches = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (candidate, _) in candidate_dirs(data_dir)? {
        if verify_private_dir(&candidate).is_err() {
            continue;
        }
        let local_db = candidate.join("tofu.db");
        if !is_regular_file_nofollow(&local_db) || !local_front_matches_shadow(&local_db, data_dir)? {
            continue;
        }
        let Ok(key) = fs::canonicalize(&local_db) else {
            continue;
        };
        if seen.insert(key) {
            matches.push(local_db);
        }
    }
    Ok(matches)
}

pub fn select(data_dir: &Path, classic: &Path) -> OpResult<Selection> {
    let mode = match env("TOFU_STORAGE_FASTPATH").to_lowercase().as_str() {
        "" | "off" => "off",
        "auto" => "auto",
        "required" => "required",
        _ => {
            return Err(StorageError::new(
                "database_invalid_payload",
                "TOFU_STORAGE_FASTPATH must be off, auto, or required",
            )
            .into())
        }
    }
    .to_owned();
    let shadow = data_dir.join(SHADOW_DIRNAME);
    let mut selection = Selection {
        path: classic.to_owned(),
        active: false,
        reason: "disabled by TOFU_STORAGE_FASTPATH=off".into(),
        mode: mode.clone(),
        benchmark: json!({}),
    };
    if mode == "off" {
        require_classic(&shadow)?;
        return Ok(selection);
    }
    let minimum = match env("TOFU_STORAGE_FASTPATH_MIN_SPEEDUP").as_str() {
        "" => 3.0,
        raw => raw
            .parse::<f64>()
            .map_err(|_| StorageError::new("database_invalid_payload", "invalid TOFU_STORAGE_FASTPATH_MIN_SPEEDUP"))?,
    };
    if !(0.0..=1000.0).contains(&minimum) {
        return Err(
            StorageError::new("database_invalid_payload", "TOFU_STORAGE_FASTPATH_MIN_SPEEDUP out of bounds").into()
        );
    }
    let explicit = env("TOFU_STORAGE_FASTPATH_DIR");
    let candidates = candidate_dirs(data_dir)?;
    let mut data_benchmark = None;
    for (candidate, temporary) in candidates {
        let local_db = candidate.join("tofu.db");
        if temporary {
            if verify_private_dir(&candidate).is_err() || !is_regular_file_nofollow(&local_db) {
                continue;
            }
        } else if ensure_private_dir(&candidate, true).is_err() || reject_symlink_if_present(&local_db).is_err() {
            continue;
        }
        if explicit.is_empty() && crate::platform::same_volume(&candidate, data_dir) {
            continue;
        }
        let probe = (|| -> OpResult<Value> {
            probe_wal(&candidate)?;
            let source = storage::size(classic)? + storage::size(&appended(classic, "-wal"))?;
            storage::require_capacity(&candidate, if is_regular_file_nofollow(&local_db) { 0 } else { source })?;
            let data = match data_benchmark {
                Some(v) => v,
                None => {
                    let v = benchmark(data_dir)?;
                    data_benchmark = Some(v);
                    v
                }
            };
            let local = benchmark(&candidate)?;
            let speedup = data / local;
            Ok(json!({"data_dir_median_fsync_ms":(data*1000.0).round()/1000.0,
                "candidate_median_fsync_ms":(local*1000.0).round()/1000.0,"speedup":(speedup*100.0).round()/100.0,"admitted":speedup>=minimum}))
        })();
        let Ok(mut bench) = probe else { continue };
        let admitted = bench["admitted"].as_bool().unwrap_or(false);
        bench.as_object_mut().expect("benchmark object").remove("admitted");
        selection.benchmark = bench;
        if !admitted {
            continue;
        }
        if verify_private_dir(&candidate).is_err() || reject_symlink_if_present(&local_db).is_err() {
            continue;
        }
        selection.path = reconcile(&candidate, &shadow, classic)?;
        selection.active = true;
        selection.reason = "activated".into();
        return Ok(selection);
    }
    if mode == "required" {
        return Err(StorageError::new("database_unavailable","TOFU_STORAGE_FASTPATH=required but no candidate passed every probe; refusing to boot a slow authority the operator explicitly rejected").into());
    }
    require_classic(&shadow)?;
    selection.reason = "no candidate passed every probe".into();
    Ok(selection)
}

fn require_classic(shadow: &Path) -> OpResult<()> {
    if let Some(value) = load(&shadow.join("manifest.json"))? {
        return Err(StorageError::new("database_unavailable",format!("fastpath durable shadow exists (generation={}); data/tofu.db may be stale and cannot be opened as authority. Stop Tofu and run `tofu-sql-authority retire-fastpath --confirm`, then set TOFU_STORAGE_FASTPATH=off.",value["generation"])).into());
    }
    Ok(())
}

fn probe_wal(directory: &Path) -> OpResult<()> {
    let path = directory.join(format!(".fastpath-probe-{}.sqlite3", uuid::Uuid::new_v4().simple()));
    let result = (|| -> OpResult<()> {
        {
            let c = Connection::open(&path)?;
            c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE probe(value TEXT NOT NULL); BEGIN IMMEDIATE; INSERT INTO probe VALUES ('committed'); COMMIT;")?;
        }
        let c = Connection::open(&path)?;
        let row: String = c.query_row("SELECT value FROM probe", [], |r| r.get(0))?;
        if row != "committed" {
            return Err(StorageError::new("database_integrity", "candidate WAL recovery probe failed").into());
        }
        Ok(())
    })();
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(appended(&path, suffix));
    }
    result
}
fn benchmark(directory: &Path) -> OpResult<f64> {
    let path = directory.join(format!(".fastpath-benchmark-{}", uuid::Uuid::new_v4().simple()));
    let result = (|| -> OpResult<f64> {
        let mut file = OpenOptions::new().create_new(true).write(true).open(&path).map_err(io)?;
        let mut bytes = [0u8; 4096];
        crate::platform::fill_os_random(&mut bytes).map_err(io)?;
        let mut samples = Vec::new();
        for _ in 0..16 {
            let at = Instant::now();
            file.seek(SeekFrom::Start(0)).map_err(io)?;
            file.write_all(&bytes).map_err(io)?;
            file.sync_all().map_err(io)?;
            samples.push(at.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        Ok((samples[7] + samples[8]) / 2.0)
    })();
    let _ = fs::remove_file(path);
    result
}

pub(super) fn reconcile(local: &Path, shadow: &Path, classic: &Path) -> OpResult<PathBuf> {
    open_verified_dir(local, false).map_err(io)?;
    let path = local.join("tofu.db");
    for suffix in ["", "-wal", "-shm"] {
        reject_symlink_if_present(&appended(&path, suffix))?;
    }
    let mut local_manifest = load(&local.join("tofu-fastpath.json"))?;
    let shadow_manifest = load(&shadow.join("manifest.json"))?;
    if path.exists() && local_manifest.as_ref().and_then(|v| v["shadow_dir"].as_str()) != shadow.to_str() {
        let quarantine = appended(&path, &format!(".foreign-{}", uuid::Uuid::new_v4().simple()));
        for suffix in ["", "-wal", "-shm"] {
            let from = appended(&path, suffix);
            if from.try_exists().map_err(io)? {
                fs::rename(from, appended(&quarantine, suffix)).map_err(io)?;
            }
        }
        sync_dir(local)?;
        local_manifest = None;
    }
    if let (Some(a), Some(b)) = (&local_manifest, &shadow_manifest) {
        if a["authority_uuid"] != b["authority_uuid"] {
            return Err(
                StorageError::new("database_integrity", "fastpath authority uuid mismatch; refusing to guess").into()
            );
        }
    }
    if path.exists() {
        return Ok(path);
    }
    if let Some(manifest) = shadow_manifest {
        let snapshot = storage::manifest_path(shadow, &manifest, "snapshot_file", "snapshot.sqlite3")?;
        if !snapshot.is_file() {
            return Err(StorageError::new("database_integrity", "fastpath shadow snapshot is missing").into());
        }
        let wal = storage::manifest_path(shadow, &manifest, "wal_file", "shadow.wal")?;
        install(&path, &snapshot, &wal)?;
        // Keep the verified restore connection alive until its replay has
        // checkpointed; the next initialization re-bases this new WAL lineage.
        let c = Connection::open(&path)?;
        let uuid: String =
            c.query_row("SELECT meta_value FROM storage_meta WHERE meta_key = 'authority_uuid'", [], |r| r.get(0))?;
        if manifest["authority_uuid"].as_str() != Some(uuid.as_str()) {
            return Err(
                StorageError::new("database_integrity", "restored shadow failed the authority uuid check").into()
            );
        }
        drop(c);
        write_json(&local.join("tofu-fastpath.json"), &json!({"authority_uuid":uuid,"shadow_dir":shadow}))?;
    } else if classic.is_file() {
        install(&path, classic, &appended(classic, "-wal"))?;
        write_json(
            &local.join("tofu-fastpath.json"),
            &json!({"authority_uuid":"","shadow_dir":shadow,"seeded_from":"classic"}),
        )?;
    }
    Ok(path)
}
pub(crate) fn install(destination: &Path, source: &Path, wal: &Path) -> OpResult<()> {
    let directory = destination.parent().ok_or_else(|| {
        StorageError::new("database_integrity", "fastpath install destination has no parent directory")
    })?;
    storage::require_capacity(directory, storage::size(source)? + storage::size(wal)?)?;
    let temporary = appended(destination, ".restore-tmp");
    let temporary_wal = appended(&temporary, "-wal");
    let at = Instant::now() + Duration::from_secs(3600);
    storage::copy_durable(source, &temporary, at)?;
    let has_wal = storage::size(wal)? > 0;
    if has_wal {
        storage::copy_durable(wal, &temporary_wal, at)?;
    }
    for suffix in ["-wal", "-shm"] {
        let stale = appended(destination, suffix);
        if stale.try_exists().map_err(io)? {
            fs::remove_file(stale).map_err(io)?;
        }
    }
    if has_wal {
        fs::rename(temporary_wal, appended(destination, "-wal")).map_err(io)?;
    }
    fs::rename(temporary, destination).map_err(io)?;
    sync_dir(directory)?;
    File::open(destination).map_err(io)?.sync_all().map_err(io)
}

#[cfg(all(test, unix))]
mod security_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn refuses_symlink_and_group_readable_candidate_dirs() {
        const MARKER: &str = "TOFU_FASTPATH_SECURITY_CASE";
        if let Ok(case) = std::env::var(MARKER) {
            let root = PathBuf::from(std::env::var("TOFU_FASTPATH_TEST_ROOT").unwrap());
            let data = root.join("data");
            let classic = data.join("tofu.db");
            let candidate = PathBuf::from(
                std::env::var("TOFU_FASTPATH_CHECK_DIR")
                    .or_else(|_| std::env::var("TOFU_STORAGE_FASTPATH_DIR"))
                    .unwrap(),
            );
            match case.as_str() {
                "symlink" | "mode-0755" | "temp-0755" => {
                    let result = select(&data, &classic);
                    assert!(result.is_err(), "{case}: expected required select to refuse unsafe candidate dir");
                    if case == "mode-0755" || case == "temp-0755" {
                        let mode = fs::symlink_metadata(&candidate).unwrap().permissions().mode() & 0o777;
                        assert_eq!(mode, 0o755, "must not chmod pre-existing unsafe candidate dir");
                    }
                    if case != "temp-0755" {
                        assert!(!candidate.join("tofu.db").exists());
                    }
                }
                "matching-fronts" => {
                    let fronts = matching_local_fronts(&data).unwrap();
                    assert!(fronts.is_empty(), "expected unsafe front to be skipped, got {fronts:?}");
                }
                other => panic!("unexpected case {other}"),
            }
            return;
        }

        let run_case = |case: &str, root: &Path, candidate: &Path| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "fastpath::selection::security_tests::refuses_symlink_and_group_readable_candidate_dirs",
                    "--nocapture",
                ])
                .env(MARKER, case)
                .env("TOFU_FASTPATH_TEST_ROOT", root)
                .env("TOFU_STORAGE_FASTPATH", "required")
                .env("TOFU_STORAGE_FASTPATH_MIN_SPEEDUP", "0")
                .env("TOFU_STORAGE_FASTPATH_DIR", candidate)
                .env_remove("TOFU_FASTPATH_CHECK_DIR");
            if case == "temp-0755" {
                command
                    .env_remove("TOFU_STORAGE_FASTPATH_DIR")
                    .env_remove("XDG_STATE_HOME")
                    .env("HOME", "/")
                    .env("TMPDIR", candidate.parent().unwrap())
                    .env("TOFU_FASTPATH_CHECK_DIR", candidate);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{case}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        fs::create_dir_all(&data).unwrap();

        let fresh = root.path().join("fresh-private");
        ensure_private_dir(&fresh, false).unwrap();
        assert_eq!(fs::symlink_metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o700);
        verify_private_dir(&fresh).unwrap();

        let target = root.path().join("real-target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("front-link");
        symlink(&target, &link).unwrap();
        assert!(ensure_private_dir(&link, false).is_err());
        run_case("symlink", root.path(), &link);
        assert!(fs::read_dir(&target).unwrap().next().is_none(), "must not touch symlink target");

        let wide = root.path().join("front-0755");
        fs::create_dir(&wide).unwrap();
        fs::set_permissions(&wide, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_dir(&wide, false).is_err());
        run_case("mode-0755", root.path(), &wide);
        assert!(fs::read_dir(&wide).unwrap().next().is_none(), "must not touch unsafe candidate dir");

        let canonical = fs::canonicalize(&data).unwrap();
        let key = &hex::encode(Sha256::digest(canonical.to_string_lossy().as_bytes()))[..12];
        let tmp_parent = tempfile::tempdir_in("/tmp").unwrap();
        let tmp_wide = tmp_parent.path().join(format!("tofu-fastpath-{}-{key}", crate::platform::current_user_tag()));
        fs::create_dir(&tmp_wide).unwrap();
        fs::write(tmp_wide.join("tofu.db"), b"attacker").unwrap();
        fs::set_permissions(&tmp_wide, fs::Permissions::from_mode(0o755)).unwrap();
        run_case("temp-0755", root.path(), &tmp_wide);

        let shadow = data.join(SHADOW_DIRNAME);
        fs::create_dir_all(&shadow).unwrap();
        write_json(&shadow.join("manifest.json"), &json!({"authority_uuid": "auth-1"})).unwrap();

        // Pre-populate matching metadata inside wide dir, symlink dir, and symlinked tofu.db.
        write_json(&wide.join("tofu-fastpath.json"), &json!({"authority_uuid": "auth-1", "shadow_dir": shadow}))
            .unwrap();
        fs::write(wide.join("tofu.db"), b"stub").unwrap();
        run_case("matching-fronts", root.path(), &wide);

        write_json(&target.join("tofu-fastpath.json"), &json!({"authority_uuid": "auth-1", "shadow_dir": shadow}))
            .unwrap();
        fs::write(target.join("tofu.db"), b"stub").unwrap();
        run_case("matching-fronts", root.path(), &link);

        let private = root.path().join("front-0700-db-link");
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        write_json(&private.join("tofu-fastpath.json"), &json!({"authority_uuid": "auth-1", "shadow_dir": shadow}))
            .unwrap();
        symlink(target.join("tofu.db"), private.join("tofu.db")).unwrap();
        run_case("matching-fronts", root.path(), &private);
    }
}
