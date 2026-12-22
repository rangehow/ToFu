//! Atomic versioned release slots, delta frontend slot assembly, pre-upgrade
//! storage backup, preflight validation, and automatic rollback primitives.
//!
//! Layout under `<install_root>`:
//! ```text
//! <install_root>/
//!   data/                       # Persistent user state (never overwritten)
//!   releases/
//!     <version>/                # Immutable slot (bin/, static/, contracts/, VERSION, release-slot.json)
//!     .staging-<nonce>/         # Scratch staging dir (renamed atomically on success)
//!   current -> releases/<ver>   # Atomic symlink (Unix) / slot pointer
//!   previous -> releases/<prev> # Previous known-good slot for instant rollback
//!   bin/tofu -> ../current/bin/tofu
//!   .tofu-release-state.json    # Atomic state & rollback history
//!   .tofu-update.lock           # Exclusive flock preventing concurrent updates
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

use super::archive::{extract_tar_archive, sha256_file_with_len, verify_file_sha256};
use super::manifest::{
    ArchiveArtifact, BinaryDigest, PlatformArtifact, ReleaseChannel, ReleaseError, ReleaseManifest,
};
use super::platform::HostPlatform;
use super::version::parse_semver;
use crate::json_store::{
    read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded,
    write_bytes_atomic_with_mode,
};
use crate::network_auth::sync_http::MAX_HEADER_BYTES;

pub const RELEASE_SLOT_SCHEMA: &str = "tofu.release-slot/v1";
pub const RELEASE_STATE_SCHEMA: &str = "tofu.release-state/v1";
pub const RELEASE_SLOT_FILE: &str = "release-slot.json";
pub const RELEASE_STATE_FILE: &str = ".tofu-release-state.json";
pub const UPDATE_LOCK_FILE: &str = ".tofu-update.lock";
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSlotMetadata {
    pub schema: String,
    pub version: String,
    pub tag: String,
    pub channel: ReleaseChannel,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_key_id: Option<String>,
    pub installed_at_unix: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub binaries: BTreeMap<String, BinaryDigest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackRecord {
    pub from_version: String,
    pub to_version: String,
    pub reason: String,
    pub at_unix: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInstallState {
    pub schema: String,
    pub machine_id: String,
    #[serde(default)]
    pub channel: ReleaseChannel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rollback: Option<RollbackRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<String>,
}

impl ReleaseInstallState {
    pub fn fresh() -> Self {
        Self {
            schema: RELEASE_STATE_SCHEMA.to_owned(),
            machine_id: uuid::Uuid::new_v4().to_string(),
            channel: ReleaseChannel::Stable,
            active_version: None,
            previous_version: None,
            staged_version: None,
            last_rollback: None,
            history: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePlan {
    UpToDate {
        current_version: String,
    },
    RolloutDeferred {
        current_version: String,
        target_version: String,
        rollout_percent: u8,
    },
    FrontendOnly {
        current_version: String,
        target_version: String,
        tag: String,
        platform_key: String,
        frontend: ArchiveArtifact,
        base_slot: PathBuf,
    },
    FullRelease {
        current_version: String,
        target_version: String,
        tag: String,
        platform_key: String,
        platform: PlatformArtifact,
        frontend: Option<ArchiveArtifact>,
        storage_engine_changed: bool,
    },
}

impl UpdatePlan {
    pub fn strategy_name(&self) -> &'static str {
        match self {
            UpdatePlan::UpToDate { .. } => "up_to_date",
            UpdatePlan::RolloutDeferred { .. } => "rollout_deferred",
            UpdatePlan::FrontendOnly { .. } => "frontend_only",
            UpdatePlan::FullRelease { .. } => "full_release",
        }
    }

    pub fn requires_restart(&self) -> bool {
        matches!(self, UpdatePlan::FullRelease { .. })
    }
}

/// Exclusive filesystem lock held across update staging/activation/rollback.
pub struct UpdateLockGuard {
    file: File,
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// Manager for an install root using atomic versioned release slots.
#[derive(Clone, Debug)]
pub struct ReleaseSlotStore {
    root: PathBuf,
}

impl ReleaseSlotStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn releases_dir(&self) -> PathBuf {
        self.root.join("releases")
    }

    pub fn current_link(&self) -> PathBuf {
        self.root.join("current")
    }

    pub fn previous_link(&self) -> PathBuf {
        self.root.join("previous")
    }

    pub fn state_path(&self) -> PathBuf {
        self.root.join(RELEASE_STATE_FILE)
    }

    pub fn slot_dir(&self, version: &str) -> Result<PathBuf, ReleaseError> {
        validate_slot_version(version)?;
        Ok(self.releases_dir().join(version))
    }

    /// True if `root` is a packaged release installation (either versioned slots
    /// or a flat prebuilt bundle) rather than a Git source checkout.
    pub fn is_packaged_install(&self) -> bool {
        self.state_path().is_file()
            || self.current_link().join(RELEASE_SLOT_FILE).is_file()
            || self.root.join(RELEASE_SLOT_FILE).is_file()
            || self.root.join(".tofu-prebuilt").is_file()
    }

    /// Acquire the exclusive per-install update lock.
    pub fn lock_exclusive(&self) -> Result<UpdateLockGuard, ReleaseError> {
        fs::create_dir_all(&self.root)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", self.root.display())))?;
        let lock_path = self.root.join(UPDATE_LOCK_FILE);
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        #[cfg(not(unix))]
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if meta.file_type().is_symlink() {
                return Err(ReleaseError::Slot(format!(
                    "refusing symlink update lock {}",
                    lock_path.display()
                )));
            }
        }
        let file = opts
            .open(&lock_path)
            .map_err(|err| ReleaseError::Io(format!("open {}: {err}", lock_path.display())))?;
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(ReleaseError::Slot(format!(
                "update lock is not a regular file: {}",
                lock_path.display()
            )));
        }
        file.lock_exclusive()
            .map_err(|err| ReleaseError::Slot(format!("could not acquire update lock: {err}")))?;
        Ok(UpdateLockGuard { file })
    }

    /// Load persistent release state, initializing a deterministic `machine_id`
    /// if no state file exists yet.
    pub fn load_or_init_state(&self) -> Result<ReleaseInstallState, ReleaseError> {
        let path = self.state_path();
        match read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES) {
            Ok(raw) => {
                let state: ReleaseInstallState = serde_json::from_slice(&raw).map_err(|err| {
                    ReleaseError::Slot(format!("parse {}: {err}", path.display()))
                })?;
                if state.schema != RELEASE_STATE_SCHEMA {
                    return Err(ReleaseError::Slot(format!(
                        "unsupported release state schema {:?} in {}",
                        state.schema,
                        path.display()
                    )));
                }
                if state.machine_id.trim().is_empty() {
                    return Err(ReleaseError::Slot(format!(
                        "empty machine_id in {}",
                        path.display()
                    )));
                }
                return Ok(state);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ReleaseError::Io(format!("read {}: {err}", path.display())));
            }
        }
        let mut state = ReleaseInstallState::fresh();
        if let Some(meta) = self.active_slot_metadata() {
            state.active_version = Some(meta.version);
            state.channel = meta.channel;
        }
        Ok(state)
    }

    pub fn save_state(&self, state: &ReleaseInstallState) -> Result<(), ReleaseError> {
        fs::create_dir_all(&self.root)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", self.root.display())))?;
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|err| ReleaseError::Slot(format!("serialize state: {err}")))?;
        write_file_atomic(&self.state_path(), &bytes)
    }

    /// Resolve the active slot directory (`current` pointer, or `root` for flat prebuilt).
    pub fn active_slot_dir(&self) -> Option<PathBuf> {
        let current = self.current_link();
        if current.exists() {
            return Some(fs::canonicalize(&current).unwrap_or(current));
        }
        let state_path = self.state_path();
        if let Ok(raw) = read_regular_nofollow_bounded(&state_path, MAX_FRAME_BODY_BYTES) {
            if let Ok(state) = serde_json::from_slice::<ReleaseInstallState>(&raw) {
                if let Some(ver) = state.active_version {
                    if let Ok(dir) = self.slot_dir(&ver) {
                        if dir.is_dir() {
                            return Some(dir);
                        }
                    }
                }
            }
        }
        if self.root.join(RELEASE_SLOT_FILE).is_file() || self.root.join(".tofu-prebuilt").is_file()
        {
            return Some(self.root.clone());
        }
        None
    }

    pub fn active_slot_metadata(&self) -> Option<ReleaseSlotMetadata> {
        let dir = self.active_slot_dir()?;
        read_slot_metadata(&dir).ok()
    }

    /// List all complete release slot versions currently present under `releases/`.
    pub fn installed_versions(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.releases_dir()) else {
            return Vec::new();
        };
        let mut versions = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.is_dir()
                && (path.join("VERSION").is_file() || path.join(RELEASE_SLOT_FILE).is_file())
            {
                versions.push(name);
            }
        }
        versions.sort();
        versions
    }

    /// Compute the optimal update plan comparing active slot metadata against a
    /// verified `ReleaseManifest`.
    pub fn plan_update(
        &self,
        manifest: &ReleaseManifest,
        host: &HostPlatform,
        current_version: &str,
        machine_id: &str,
        force_rollout: bool,
        allow_same_version: bool,
    ) -> Result<UpdatePlan, ReleaseError> {
        let (platform_key, platform_artifact) = manifest
            .select_platform(host)
            .ok_or_else(|| ReleaseError::UnsupportedPlatform(host.primary_target()))?;

        let active_meta = self.active_slot_metadata();
        let active_ver = active_meta
            .as_ref()
            .map(|m| m.version.as_str())
            .unwrap_or(current_version);

        let is_newer = match (parse_semver(active_ver), parse_semver(&manifest.version)) {
            (Some(cur), Some(target)) => target > cur,
            _ => active_ver != manifest.version,
        };
        if !is_newer && !allow_same_version {
            return Ok(UpdatePlan::UpToDate {
                current_version: active_ver.to_owned(),
            });
        }

        let mandatory = manifest.requires_minimum_upgrade(active_ver);
        if !force_rollout && !mandatory && !manifest.rollout_eligible(machine_id) {
            return Ok(UpdatePlan::RolloutDeferred {
                current_version: active_ver.to_owned(),
                target_version: manifest.version.clone(),
                rollout_percent: manifest.rollout_percent,
            });
        }

        let frontend_comp = manifest.components.get("frontend").cloned();

        let base_slot_opt = self.active_slot_dir();
        let active_binaries: BTreeMap<String, BinaryDigest> = active_meta
            .as_ref()
            .filter(|m| !m.binaries.is_empty())
            .map(|m| m.binaries.clone())
            .unwrap_or_else(|| {
                base_slot_opt
                    .as_deref()
                    .map(|dir| {
                        compute_slot_binary_digests(
                            dir,
                            platform_artifact.binaries.keys().map(String::as_str),
                        )
                    })
                    .unwrap_or_default()
            });

        // Detect fast-path frontend-only update:
        // Active slot has matching platform binary digests AND a standalone frontend
        // component exists in the manifest with a different sha256.
        if let (Some(base_slot), Some(frontend)) = (base_slot_opt.as_ref(), frontend_comp.as_ref())
        {
            let binaries_identical = !platform_artifact.binaries.is_empty()
                && !active_binaries.is_empty()
                && platform_artifact.binaries == active_binaries;
            let frontend_changed = active_meta
                .as_ref()
                .and_then(|m| m.frontend_sha256.as_deref())
                != Some(frontend.sha256.as_str());
            if binaries_identical && frontend_changed && base_slot != &self.root {
                return Ok(UpdatePlan::FrontendOnly {
                    current_version: active_ver.to_owned(),
                    target_version: manifest.version.clone(),
                    tag: manifest.tag.clone(),
                    platform_key: platform_key.to_owned(),
                    frontend: frontend.clone(),
                    base_slot: base_slot.clone(),
                });
            }
        }

        let storage_engine_changed = match (
            active_binaries.get("tofu-db"),
            platform_artifact.binaries.get("tofu-db"),
        ) {
            (Some(old_db), Some(new_db)) => old_db.sha256 != new_db.sha256,
            _ => true,
        };

        Ok(UpdatePlan::FullRelease {
            current_version: active_ver.to_owned(),
            target_version: manifest.version.clone(),
            tag: manifest.tag.clone(),
            platform_key: platform_key.to_owned(),
            platform: platform_artifact.clone(),
            frontend: frontend_comp,
            storage_engine_changed,
        })
    }

    /// Verify a downloaded platform archive, extract into private scratch space,
    /// run preflight checks, write `release-slot.json`, and atomically publish
    /// into `releases/<version>`.
    pub fn stage_full_release_from_archive(
        &self,
        manifest: &ReleaseManifest,
        platform_key: &str,
        platform_artifact: &PlatformArtifact,
        archive_path: &Path,
        expected_sha256: &str,
        compression: super::manifest::ArchiveCompression,
        verified_key_id: Option<&str>,
        run_binary_probe: bool,
    ) -> Result<PathBuf, ReleaseError> {
        let target_slot = self.slot_dir(&manifest.version)?;
        verify_file_sha256(archive_path, expected_sha256, &manifest.version)?;

        let releases = self.releases_dir();
        fs::create_dir_all(&releases)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", releases.display())))?;
        let staging_dir = releases.join(format!(
            ".staging-{}-{}",
            manifest.version,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&staging_dir)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", staging_dir.display())))?;

        let result = (|| -> Result<PathBuf, ReleaseError> {
            extract_tar_archive(archive_path, compression, &staging_dir)?;

            // Verify every declared binary digest inside the extracted slot.
            let mut recorded_binaries = BTreeMap::new();
            for (name, expected) in &platform_artifact.binaries {
                let Some(bin_path) = locate_slot_binary(&staging_dir, name) else {
                    return Err(ReleaseError::Slot(format!(
                        "declared binary {name:?} missing from extracted release"
                    )));
                };
                let (actual_sha, actual_size) = sha256_file_with_len(&bin_path)?;
                if !actual_sha.eq_ignore_ascii_case(&expected.sha256) {
                    return Err(ReleaseError::ChecksumMismatch {
                        file: name.clone(),
                        expected: expected.sha256.clone(),
                        actual: actual_sha,
                    });
                }
                recorded_binaries.insert(
                    name.clone(),
                    BinaryDigest {
                        sha256: actual_sha,
                        size: actual_size,
                    },
                );
            }

            let meta = ReleaseSlotMetadata {
                schema: RELEASE_SLOT_SCHEMA.to_owned(),
                version: manifest.version.clone(),
                tag: manifest.tag.clone(),
                channel: manifest.channel,
                platform: platform_key.to_owned(),
                git_commit: manifest.git_commit.clone(),
                frontend_sha256: manifest
                    .components
                    .get("frontend")
                    .map(|c| c.sha256.clone()),
                verified_key_id: verified_key_id.map(str::to_owned),
                installed_at_unix: unix_now(),
                binaries: if recorded_binaries.is_empty() {
                    platform_artifact.binaries.clone()
                } else {
                    recorded_binaries
                },
            };
            write_slot_metadata(&staging_dir, &meta)?;
            preflight_slot(&staging_dir, &manifest.version, run_binary_probe)?;
            commit_staging_dir(&staging_dir, &target_slot)?;
            Ok(target_slot)
        })();

        if result.is_err() {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        result
    }

    /// Fast-path delta frontend update: creates a new immutable slot by
    /// hardlinking unchanged binaries & contracts from `base_slot` and unpacking
    /// ONLY the verified frontend archive into `static/`.
    pub fn stage_frontend_only_from_archive(
        &self,
        manifest: &ReleaseManifest,
        platform_key: &str,
        base_slot: &Path,
        frontend_archive: &Path,
        expected_sha256: &str,
        compression: super::manifest::ArchiveCompression,
        verified_key_id: Option<&str>,
    ) -> Result<PathBuf, ReleaseError> {
        let target_slot = self.slot_dir(&manifest.version)?;
        verify_file_sha256(frontend_archive, expected_sha256, "frontend")?;
        let base_binaries = read_slot_metadata(base_slot)
            .ok()
            .filter(|m| !m.binaries.is_empty())
            .map(|m| m.binaries)
            .unwrap_or_else(|| {
                manifest
                    .platforms
                    .get(platform_key)
                    .map(|p| {
                        compute_slot_binary_digests(
                            base_slot,
                            p.binaries.keys().map(String::as_str),
                        )
                    })
                    .unwrap_or_default()
            });

        let releases = self.releases_dir();
        fs::create_dir_all(&releases)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", releases.display())))?;
        let staging_dir = releases.join(format!(
            ".staging-fe-{}-{}",
            manifest.version,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&staging_dir)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", staging_dir.display())))?;

        let result = (|| -> Result<PathBuf, ReleaseError> {
            // Hardlink (or copy across filesystems) everything except static/,
            // index.html (avoid in-place mutation of hardlinked base index.html),
            // VERSION, and slot metadata.
            clone_tree_hardlinked(
                base_slot,
                &staging_dir,
                &["static", "index.html", RELEASE_SLOT_FILE, "VERSION"],
            )?;
            // Unpack the fresh frontend archive (contains `static/...` and optional `index.html`).
            extract_tar_archive(frontend_archive, compression, &staging_dir)?;
            if !staging_dir.join("index.html").exists() && base_slot.join("index.html").is_file() {
                fs::copy(base_slot.join("index.html"), staging_dir.join("index.html"))
                    .map_err(|err| ReleaseError::Io(format!("copy fallback index.html: {err}")))?;
            }
            write_file_atomic(
                &staging_dir.join("VERSION"),
                format!("{}\n", manifest.version).as_bytes(),
            )?;

            let meta = ReleaseSlotMetadata {
                schema: RELEASE_SLOT_SCHEMA.to_owned(),
                version: manifest.version.clone(),
                tag: manifest.tag.clone(),
                channel: manifest.channel,
                platform: platform_key.to_owned(),
                git_commit: manifest.git_commit.clone(),
                frontend_sha256: Some(expected_sha256.to_ascii_lowercase()),
                verified_key_id: verified_key_id.map(str::to_owned),
                installed_at_unix: unix_now(),
                binaries: base_binaries,
            };
            write_slot_metadata(&staging_dir, &meta)?;
            preflight_slot(&staging_dir, &manifest.version, false)?;
            commit_staging_dir(&staging_dir, &target_slot)?;
            Ok(target_slot)
        })();

        if result.is_err() {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        result
    }

    /// Back up `data/tofudb-authority` before activating a release that changes `tofu-db`.
    pub fn backup_tofudb_before_upgrade(
        &self,
        from_version: &str,
        to_version: &str,
    ) -> Result<Option<PathBuf>, ReleaseError> {
        let authority = self.root.join("data/tofudb-authority");
        if !authority.is_dir() {
            return Ok(None);
        }
        let backups_root = self.root.join("data/backups");
        fs::create_dir_all(&backups_root)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", backups_root.display())))?;
        let label = format!(
            "pre-update-{}-to-{}-{}",
            sanitize_label(from_version),
            sanitize_label(to_version),
            unix_now()
        );
        let temp_dest = backups_root.join(format!(".{label}.staging"));
        let final_dest = backups_root.join(label);
        if let Err(err) = copy_dir_recursive(&authority, &temp_dest) {
            let _ = fs::remove_dir_all(&temp_dest);
            return Err(err);
        }
        fs::rename(&temp_dest, &final_dest).map_err(|err| {
            let _ = fs::remove_dir_all(&temp_dest);
            ReleaseError::Io(format!(
                "commit storage backup {}: {err}",
                final_dest.display()
            ))
        })?;
        Ok(Some(final_dest))
    }

    /// Atomically activate a staged version slot as `current`, preserving the
    /// prior slot as `previous` for instant rollback, and refreshing `bin/tofu`.
    pub fn activate_slot(&self, version: &str) -> Result<ReleaseInstallState, ReleaseError> {
        let slot = self.slot_dir(version)?;
        if !slot.is_dir() {
            return Err(ReleaseError::Slot(format!(
                "staged release slot {version} does not exist"
            )));
        }
        let mut state = self.load_or_init_state()?;
        let prev = state.active_version.clone();
        if let Some(prev_ver) = prev.as_deref() {
            if prev_ver != version {
                if let Ok(prev_dir) = self.slot_dir(prev_ver) {
                    if prev_dir.is_dir() {
                        atomic_update_link(
                            &self.previous_link(),
                            &PathBuf::from("releases").join(prev_ver),
                        )?;
                        state.previous_version = Some(prev_ver.to_owned());
                    }
                }
            }
        }
        atomic_update_link(
            &self.current_link(),
            &PathBuf::from("releases").join(version),
        )?;
        self.refresh_top_level_bin_shims(&slot)?;

        state.active_version = Some(version.to_owned());
        state.staged_version = None;
        if state.history.last().map(String::as_str) != Some(version) {
            state.history.push(version.to_owned());
            if state.history.len() > 20 {
                let drain = state.history.len() - 20;
                state.history.drain(0..drain);
            }
        }
        self.save_state(&state)?;
        Ok(state)
    }

    /// Atomically roll back `current` to `previous` and record the rollback reason.
    pub fn rollback_to_previous(&self, reason: &str) -> Result<ReleaseInstallState, ReleaseError> {
        let mut state = self.load_or_init_state()?;
        let prev_ver = state.previous_version.clone().ok_or_else(|| {
            ReleaseError::Slot("no previous release slot is available for rollback".into())
        })?;
        let prev_dir = self.slot_dir(&prev_ver)?;
        if !prev_dir.is_dir() {
            return Err(ReleaseError::Slot(format!(
                "previous release slot {prev_ver} is missing from disk"
            )));
        }
        let failed_ver = state
            .active_version
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        atomic_update_link(
            &self.current_link(),
            &PathBuf::from("releases").join(&prev_ver),
        )?;
        self.refresh_top_level_bin_shims(&prev_dir)?;

        state.active_version = Some(prev_ver.clone());
        state.previous_version = None;
        state.last_rollback = Some(RollbackRecord {
            from_version: failed_ver,
            to_version: prev_ver,
            reason: reason.to_owned(),
            at_unix: unix_now(),
        });
        self.save_state(&state)?;
        Ok(state)
    }

    /// Remove superseded release slots while always preserving `active`,
    /// `previous`, `staged`, and up to `keep_extra` newest historical slots.
    pub fn prune_old_slots(&self, keep_extra: usize) -> Result<Vec<String>, ReleaseError> {
        let state = self.load_or_init_state()?;
        let mut protected = BTreeSet::new();
        if let Some(v) = state.active_version {
            protected.insert(v);
        }
        if let Some(v) = state.previous_version {
            protected.insert(v);
        }
        if let Some(v) = state.staged_version {
            protected.insert(v);
        }
        let mut removable: Vec<String> = self
            .installed_versions()
            .into_iter()
            .filter(|v| !protected.contains(v))
            .collect();
        removable.sort_by(|a, b| parse_semver(b).cmp(&parse_semver(a)).then_with(|| b.cmp(a)));
        let mut removed = Vec::new();
        for version in removable.into_iter().skip(keep_extra) {
            if let Ok(dir) = self.slot_dir(&version) {
                if fs::remove_dir_all(&dir).is_ok() {
                    removed.push(version);
                }
            }
        }
        Ok(removed)
    }

    fn refresh_top_level_bin_shims(&self, slot: &Path) -> Result<(), ReleaseError> {
        let bin_dir = self.root.join("bin");
        fs::create_dir_all(&bin_dir)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", bin_dir.display())))?;
        let exe_suffix = std::env::consts::EXE_SUFFIX;
        let candidate_rel = if slot.join(format!("bin/tofu{exe_suffix}")).is_file() {
            format!("../current/bin/tofu{exe_suffix}")
        } else if slot
            .join(format!("target/release/tofu{exe_suffix}"))
            .is_file()
        {
            format!("../current/target/release/tofu{exe_suffix}")
        } else {
            return Ok(());
        };
        atomic_update_link(
            &bin_dir.join(format!("tofu{exe_suffix}")),
            Path::new(&candidate_rel),
        )?;
        // Never touch top-level tracked paths if a git checkout sits at `self.root`.
        if self.root.join(".git").exists() {
            return Ok(());
        }
        // Route read-only runtime assets through `current/...` so one atomic
        // `current` flip switches binaries, frontend, contracts, and VERSION together.
        for entry in [
            "VERSION",
            "index.html",
            "static",
            "contracts",
            "browser_extension",
        ] {
            if !slot.join(entry).exists() {
                continue;
            }
            let top = self.root.join(entry);
            let can_replace = match top.symlink_metadata() {
                Ok(meta) => meta.file_type().is_symlink() || meta.is_file(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            };
            if can_replace {
                atomic_update_link(&top, &PathBuf::from("current").join(entry))?;
            }
        }
        Ok(())
    }
}

/// Validate a staged release slot BEFORE activating it:
/// - `VERSION` exists and matches expected version
/// - `static/vite/manifest.json` exists and every referenced asset file exists
/// - Core executables (`tofu`, `tofu-server`, `tofu-db`) exist and are executable
/// - Optional live binary self-check (`tofu --version`) catches ABI/glibc errors.
pub fn preflight_slot(
    slot_dir: &Path,
    expected_version: &str,
    run_binary_probe: bool,
) -> Result<(), ReleaseError> {
    let version_text =
        read_regular_nofollow_to_string_bounded(&slot_dir.join("VERSION"), MAX_FRAME_BODY_BYTES)
            .map_err(|err| {
                ReleaseError::Slot(format!(
                    "staged slot missing VERSION at {}: {err}",
                    slot_dir.display()
                ))
            })?;
    if version_text.trim() != expected_version {
        return Err(ReleaseError::Slot(format!(
            "staged VERSION {:?} does not match manifest {expected_version:?}",
            version_text.trim()
        )));
    }
    validate_packaged_vite_manifest(slot_dir)?;
    for bin in ["tofu", "tofu-server", "tofu-db"] {
        let Some(path) = locate_slot_binary(slot_dir, bin) else {
            return Err(ReleaseError::Slot(format!(
                "staged slot is missing required binary {bin:?}"
            )));
        };
        if !is_executable(&path) {
            return Err(ReleaseError::Slot(format!(
                "staged binary is not executable: {}",
                path.display()
            )));
        }
    }
    if run_binary_probe {
        if let Some(tofu_bin) = locate_slot_binary(slot_dir, "tofu") {
            run_bounded_version_probe(&tofu_bin, slot_dir)?;
        }
    }
    Ok(())
}

/// Validate `static/vite/manifest.json` inside a packaged release tree WITHOUT
/// requiring authoring `frontend/src/` sources.
pub fn validate_packaged_vite_manifest(root: &Path) -> Result<(), ReleaseError> {
    let live = root.join("static/vite");
    let manifest_path = live.join("manifest.json");
    let text = read_regular_nofollow_to_string_bounded(&manifest_path, MAX_FRAME_BODY_BYTES)
        .map_err(|err| {
            ReleaseError::Slot(format!(
                "missing packaged Vite manifest {}: {err}",
                manifest_path.display()
            ))
        })?;
    let doc: Value = serde_json::from_str(&text)
        .map_err(|err| ReleaseError::Slot(format!("invalid Vite manifest JSON: {err}")))?;
    let rows = doc
        .as_object()
        .ok_or_else(|| ReleaseError::Slot("Vite manifest root must be an object".into()))?;
    if rows.is_empty() {
        return Err(ReleaseError::Slot("Vite manifest is empty".into()));
    }
    for (key, row) in rows {
        let Some(obj) = row.as_object() else {
            return Err(ReleaseError::Slot(format!(
                "Vite manifest entry {key:?} is not an object"
            )));
        };
        if let Some(file) = obj.get("file").and_then(Value::as_str) {
            verify_vite_asset(&live, file)?;
        }
        for field in ["css", "assets"] {
            if let Some(arr) = obj.get(field).and_then(Value::as_array) {
                for item in arr {
                    if let Some(file) = item.as_str() {
                        verify_vite_asset(&live, file)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn verify_vite_asset(live: &Path, relative: &str) -> Result<(), ReleaseError> {
    if !relative.starts_with("assets/")
        || relative.contains('\\')
        || Path::new(relative).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(ReleaseError::Slot(format!(
            "unsafe Vite asset path in manifest: {relative:?}"
        )));
    }
    if !live.join(relative).is_file() {
        return Err(ReleaseError::Slot(format!(
            "packaged Vite asset missing: {relative}"
        )));
    }
    Ok(())
}

pub fn locate_slot_binary(slot_dir: &Path, name: &str) -> Option<PathBuf> {
    let suffix = std::env::consts::EXE_SUFFIX;
    for rel in [
        format!("bin/{name}{suffix}"),
        format!("target/release/{name}{suffix}"),
        format!("bin/{name}"),
        format!("target/release/{name}"),
    ] {
        let candidate = slot_dir.join(rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(25);

type PipeDrainer = (JoinHandle<()>, mpsc::Receiver<Vec<u8>>);

fn drain_pipe_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut retained = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(retained.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    retained.extend_from_slice(&chunk[..take]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    retained
}

fn spawn_pipe_drainer<R: Read + Send + 'static>(reader: R) -> io::Result<PipeDrainer> {
    let (tx, rx) = mpsc::sync_channel(1);
    let handle = thread::Builder::new().spawn(move || {
        let _ = tx.send(drain_pipe_bounded(reader, MAX_HEADER_BYTES));
    })?;
    Ok((handle, rx))
}

fn join_pipe_drainer(drainer: Option<PipeDrainer>, deadline: Instant) -> Vec<u8> {
    let Some((handle, rx)) = drainer else {
        return Vec::new();
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    let received = if remaining.is_zero() {
        rx.try_recv().map_err(|err| match err {
            mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
            mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
        })
    } else {
        rx.recv_timeout(remaining)
    };
    match received {
        Ok(bytes) => {
            let _ = handle.join();
            bytes
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            Vec::new()
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Detach the reader thread rather than blocking indefinitely if a
            // leaked grandchild still holds the pipe write end open.
            drop(handle);
            Vec::new()
        }
    }
}

/// Execute a probe subprocess with `stdin` forced to `Stdio::null()`, concurrent
/// stdout/stderr draining capped at [`MAX_HEADER_BYTES`] retained bytes per stream
/// (excess drained to EOF so full OS pipe buffers never deadlock), and a bounded
/// wall-clock `timeout`.
///
/// On timeout or wait error, kills and reaps the direct child and detaches pipe
/// reader threads without blocking on leaked grandchildren holding pipe fds.
pub(super) fn run_bounded_probe_command(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<Output> {
    let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "subprocess timeout exceeds representable Instant",
        )
    })?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout_drainer = match child.stdout.take().map(spawn_pipe_drainer).transpose() {
        Ok(drainer) => drainer,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };
    let stderr_drainer = match child.stderr.take().map(spawn_pipe_drainer).transpose() {
        Ok(drainer) => drainer,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            drop(stdout_drainer);
            return Err(err);
        }
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(stdout_drainer);
                    drop(stderr_drainer);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "subprocess timed out",
                    ));
                }
                thread::sleep(remaining.min(PROBE_POLL_INTERVAL));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(stdout_drainer);
                drop(stderr_drainer);
                return Err(err);
            }
        }
    };
    let stdout = join_pipe_drainer(stdout_drainer, deadline);
    let stderr = join_pipe_drainer(stderr_drainer, deadline);
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn run_bounded_version_probe(binary: &Path, slot_dir: &Path) -> Result<(), ReleaseError> {
    let mut command = Command::new(binary);
    command.args(["--version", "--project"]).arg(slot_dir);
    let output = run_bounded_probe_command(&mut command, PREFLIGHT_TIMEOUT).map_err(|err| {
        if err.kind() == io::ErrorKind::TimedOut {
            ReleaseError::Slot("preflight `tofu --version` timed out".to_owned())
        } else {
            ReleaseError::Slot(format!(
                "preflight failed to execute {} (possible ABI/arch mismatch): {err}",
                binary.display()
            ))
        }
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(ReleaseError::Slot(format!(
        "preflight `tofu --version` exited {}: {stderr}",
        output.status
    )))
}

pub fn read_slot_metadata(slot_dir: &Path) -> Result<ReleaseSlotMetadata, ReleaseError> {
    let path = slot_dir.join(RELEASE_SLOT_FILE);
    let raw = read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES)
        .map_err(|err| ReleaseError::Io(format!("read {}: {err}", path.display())))?;
    let meta: ReleaseSlotMetadata = serde_json::from_slice(&raw)
        .map_err(|err| ReleaseError::Slot(format!("parse {}: {err}", path.display())))?;
    Ok(meta)
}

pub fn write_slot_metadata(
    slot_dir: &Path,
    meta: &ReleaseSlotMetadata,
) -> Result<(), ReleaseError> {
    let bytes = serde_json::to_vec_pretty(meta)
        .map_err(|err| ReleaseError::Slot(format!("serialize slot metadata: {err}")))?;
    write_file_atomic(&slot_dir.join(RELEASE_SLOT_FILE), &bytes)
}

fn compute_slot_binary_digests<'a>(
    slot_dir: &Path,
    names: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, BinaryDigest> {
    let mut out = BTreeMap::new();
    for name in names {
        let candidate = [
            slot_dir.join("bin").join(name),
            slot_dir.join("bin").join(format!("{name}.exe")),
            slot_dir.join("target/release").join(name),
            slot_dir.join("target/release").join(format!("{name}.exe")),
        ]
        .into_iter()
        .find(|path| path.is_file());
        if let Some(path) = candidate {
            if let Ok((sha256, size)) = sha256_file_with_len(&path) {
                out.insert(name.to_owned(), BinaryDigest { sha256, size });
            }
        }
    }
    out
}

fn commit_staging_dir(staging_dir: &Path, target_slot: &Path) -> Result<(), ReleaseError> {
    if target_slot.exists() {
        let displaced = target_slot.with_file_name(format!(
            ".replaced-{}-{}",
            target_slot
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "slot".to_owned()),
            uuid::Uuid::new_v4()
        ));
        fs::rename(target_slot, &displaced)
            .map_err(|err| ReleaseError::Io(format!("displace existing slot: {err}")))?;
        if let Err(err) = fs::rename(staging_dir, target_slot) {
            let _ = fs::rename(&displaced, target_slot);
            return Err(ReleaseError::Io(format!("commit staged slot: {err}")));
        }
        let _ = fs::remove_dir_all(&displaced);
        return Ok(());
    }
    fs::rename(staging_dir, target_slot)
        .map_err(|err| ReleaseError::Io(format!("commit staged slot: {err}")))
}

fn clone_tree_hardlinked(
    src: &Path,
    dest: &Path,
    skip_top_level: &[&str],
) -> Result<(), ReleaseError> {
    fs::create_dir_all(dest)
        .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", dest.display())))?;
    for entry in fs::read_dir(src)
        .map_err(|err| ReleaseError::Io(format!("read_dir {}: {err}", src.display())))?
    {
        let entry = entry.map_err(|err| ReleaseError::Io(err.to_string()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if skip_top_level.iter().any(|s| *s == name_str) {
            continue;
        }
        clone_entry_recursive(&entry.path(), &dest.join(&name))?;
    }
    Ok(())
}

fn clone_entry_recursive(src: &Path, dest: &Path) -> Result<(), ReleaseError> {
    let meta = fs::symlink_metadata(src)
        .map_err(|err| ReleaseError::Io(format!("stat {}: {err}", src.display())))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)
            .map_err(|err| ReleaseError::Io(format!("readlink {}: {err}", src.display())))?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, dest)
                .map_err(|err| ReleaseError::Io(format!("symlink {}: {err}", dest.display())))?;
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            if src.is_file() {
                fs::copy(src, dest)
                    .map_err(|err| ReleaseError::Io(format!("copy {}: {err}", dest.display())))?;
            }
        }
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)
            .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", dest.display())))?;
        for entry in fs::read_dir(src)
            .map_err(|err| ReleaseError::Io(format!("read_dir {}: {err}", src.display())))?
        {
            let entry = entry.map_err(|err| ReleaseError::Io(err.to_string()))?;
            clone_entry_recursive(&entry.path(), &dest.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if fs::hard_link(src, dest).is_err() {
        fs::copy(src, dest)
            .map_err(|err| ReleaseError::Io(format!("copy {}: {err}", dest.display())))?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<(), ReleaseError> {
    fs::create_dir_all(dest)
        .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", dest.display())))?;
    for entry in fs::read_dir(src)
        .map_err(|err| ReleaseError::Io(format!("read_dir {}: {err}", src.display())))?
    {
        let entry = entry.map_err(|err| ReleaseError::Io(err.to_string()))?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| ReleaseError::Io(format!("stat {}: {err}", path.display())))?;
        if meta.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if meta.is_file() {
            fs::copy(&path, &target).map_err(|err| {
                ReleaseError::Io(format!(
                    "copy {} -> {}: {err}",
                    path.display(),
                    target.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn atomic_update_link(link_path: &Path, target: &Path) -> Result<(), ReleaseError> {
    let parent = link_path
        .parent()
        .ok_or_else(|| ReleaseError::Slot(format!("link {} has no parent", link_path.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| ReleaseError::Io(format!("mkdir {}: {err}", parent.display())))?;
    #[cfg(unix)]
    {
        let tmp = parent.join(format!(
            ".{}.tmp.{}",
            link_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "link".to_owned()),
            uuid::Uuid::new_v4()
        ));
        std::os::unix::fs::symlink(target, &tmp).map_err(|err| {
            ReleaseError::Io(format!(
                "symlink {} -> {}: {err}",
                tmp.display(),
                target.display()
            ))
        })?;
        if let Err(err) = fs::rename(&tmp, link_path) {
            let _ = fs::remove_file(&tmp);
            return Err(ReleaseError::Io(format!(
                "atomic swap {}: {err}",
                link_path.display()
            )));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // On non-Unix, write an atomic slot pointer file beside the directory.
        let pointer = link_path.with_extension("slot");
        write_file_atomic(&pointer, target.to_string_lossy().as_bytes())
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), ReleaseError> {
    write_bytes_atomic_with_mode(path, bytes, 0o644)
        .map_err(|err| ReleaseError::Io(format!("write {}: {err}", path.display())))
}

fn validate_slot_version(version: &str) -> Result<(), ReleaseError> {
    let trimmed = version.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(ReleaseError::Slot(format!(
            "unsafe release version {version:?}"
        )));
    }
    Ok(())
}

fn sanitize_label(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_update::archive::pack_directory_tar;
    use crate::self_update::manifest::{
        ArchiveCompression, ReleaseSigningKeypair, RELEASE_MANIFEST_SCHEMA,
    };
    use tempfile::TempDir;

    fn make_executable(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn build_release_fixture(
        root: &Path,
        version: &str,
        tofu_db_body: &str,
        frontend_js_body: &str,
    ) -> (
        PathBuf,
        String,
        u64,
        PathBuf,
        String,
        u64,
        BTreeMap<String, BinaryDigest>,
    ) {
        let tree = root.join(format!("tree-{version}"));
        fs::create_dir_all(tree.join("static/vite/assets")).unwrap();
        fs::create_dir_all(tree.join("contracts")).unwrap();
        fs::write(tree.join("VERSION"), format!("{version}\n")).unwrap();
        fs::write(tree.join("contracts/storage_v2.json"), "{}\n").unwrap();
        fs::write(
            tree.join("static/vite/manifest.json"),
            r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
        )
        .unwrap();
        fs::write(tree.join("static/vite/assets/main.js"), frontend_js_body).unwrap();
        make_executable(
            &tree.join("bin/tofu"),
            &format!("#!/bin/sh\necho tofu {version}\n"),
        );
        make_executable(&tree.join("bin/tofu-server"), "#!/bin/sh\necho server\n");
        make_executable(&tree.join("bin/tofu-db"), tofu_db_body);

        let mut binaries = BTreeMap::new();
        for name in ["tofu", "tofu-server", "tofu-db"] {
            let (sha, size) = sha256_file_with_len(&tree.join("bin").join(name)).unwrap();
            binaries.insert(name.to_owned(), BinaryDigest { sha256: sha, size });
        }

        let full_archive = root.join(format!("tofu-{version}.tar.zst"));
        let (full_sha, full_size) =
            pack_directory_tar(&tree, &full_archive, ArchiveCompression::Zstd).unwrap();

        let fe_tree = root.join(format!("fe-{version}"));
        fs::create_dir_all(fe_tree.join("static/vite/assets")).unwrap();
        fs::write(
            fe_tree.join("static/vite/manifest.json"),
            r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
        )
        .unwrap();
        fs::write(fe_tree.join("static/vite/assets/main.js"), frontend_js_body).unwrap();
        let fe_archive = root.join(format!("tofu-frontend-{version}.tar.zst"));
        let (fe_sha, fe_size) =
            pack_directory_tar(&fe_tree, &fe_archive, ArchiveCompression::Zstd).unwrap();

        (
            full_archive,
            full_sha,
            full_size,
            fe_archive,
            fe_sha,
            fe_size,
            binaries,
        )
    }

    fn manifest_for(
        version: &str,
        full_file: &str,
        full_sha: &str,
        full_size: u64,
        fe_file: &str,
        fe_sha: &str,
        fe_size: u64,
        binaries: BTreeMap<String, BinaryDigest>,
    ) -> ReleaseManifest {
        ReleaseManifest {
            schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
            version: version.to_owned(),
            tag: format!("v{version}"),
            channel: ReleaseChannel::Stable,
            published_at: "2026-12-12T05:00:00Z".to_owned(),
            git_commit: None,
            min_supported_version: None,
            rollout_percent: 100,
            notes_url: None,
            mirrors: vec!["file:///tmp/unused".to_owned()],
            components: BTreeMap::from([(
                "frontend".to_owned(),
                ArchiveArtifact {
                    file: fe_file.to_owned(),
                    sha256: fe_sha.to_owned(),
                    size: fe_size,
                    compression: ArchiveCompression::Zstd,
                    fallback_file: None,
                    fallback_sha256: None,
                    fallback_size: None,
                    fallback_compression: None,
                },
            )]),
            platforms: BTreeMap::from([(
                "linux-x86_64-musl".to_owned(),
                PlatformArtifact {
                    file: full_file.to_owned(),
                    sha256: full_sha.to_owned(),
                    size: full_size,
                    compression: ArchiveCompression::Zstd,
                    fallback_file: None,
                    fallback_sha256: None,
                    fallback_size: None,
                    fallback_compression: None,
                    min_glibc: None,
                    binaries,
                },
            )]),
        }
    }

    #[test]
    fn full_install_delta_frontend_upgrade_storage_backup_and_rollback_cycle() {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let store = ReleaseSlotStore::new(&install_root);
        let host = HostPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            is_musl: false,
            glibc_version: Some((2, 35)),
        };
        let key = ReleaseSigningKeypair::generate().unwrap();

        // Seed existing TofuDB data that must never be destroyed across updates.
        fs::create_dir_all(install_root.join("data/tofudb-authority")).unwrap();
        fs::write(install_root.join("data/tofudb-authority/CONTROL"), b"db-v1").unwrap();

        // 1. Initial full release 0.20.0.
        let (a1, s1, sz1, _fe1, fes1, fesz1, bins1) = build_release_fixture(
            tmp.path(),
            "0.20.0",
            "#!/bin/sh\necho db-1\n",
            "console.log('ui-1');",
        );
        let m1 = manifest_for(
            "0.20.0",
            "tofu-0.20.0.tar.zst",
            &s1,
            sz1,
            "tofu-frontend-0.20.0.tar.zst",
            &fes1,
            fesz1,
            bins1.clone(),
        );
        let _lock = store.lock_exclusive().unwrap();
        let slot1 = store
            .stage_full_release_from_archive(
                &m1,
                "linux-x86_64-musl",
                &m1.platforms["linux-x86_64-musl"],
                &a1,
                &s1,
                ArchiveCompression::Zstd,
                Some(&key.key_id()),
                true,
            )
            .unwrap();
        assert!(slot1.join("bin/tofu").is_file());
        let st1 = store.activate_slot("0.20.0").unwrap();
        assert_eq!(st1.active_version.as_deref(), Some("0.20.0"));
        assert!(install_root.join("bin/tofu").exists());

        // 2. Frontend-only release 0.20.1 (identical binaries, changed frontend).
        let (_a2, s2, sz2, fe2, fes2, fesz2, _bins2) = build_release_fixture(
            tmp.path(),
            "0.20.1",
            "#!/bin/sh\necho db-1\n",
            "console.log('ui-2');",
        );
        let m2 = manifest_for(
            "0.20.1",
            "tofu-0.20.1.tar.zst",
            &s2,
            sz2,
            "tofu-frontend-0.20.1.tar.zst",
            &fes2,
            fesz2,
            bins1,
        );
        let plan2 = store
            .plan_update(&m2, &host, "0.20.0", &st1.machine_id, false, false)
            .unwrap();
        assert_eq!(plan2.strategy_name(), "frontend_only");
        assert!(!plan2.requires_restart());
        let base_slot = match plan2 {
            UpdatePlan::FrontendOnly { base_slot, .. } => base_slot,
            other => panic!("expected FrontendOnly, got {other:?}"),
        };
        store
            .stage_frontend_only_from_archive(
                &m2,
                "linux-x86_64-musl",
                &base_slot,
                &fe2,
                &fes2,
                ArchiveCompression::Zstd,
                Some(&key.key_id()),
            )
            .unwrap();
        let st2 = store.activate_slot("0.20.1").unwrap();
        assert_eq!(st2.active_version.as_deref(), Some("0.20.1"));
        assert_eq!(st2.previous_version.as_deref(), Some("0.20.0"));
        assert_eq!(
            fs::read_to_string(
                store
                    .active_slot_dir()
                    .unwrap()
                    .join("static/vite/assets/main.js")
            )
            .unwrap(),
            "console.log('ui-2');"
        );

        // 3. Full release 0.21.0 with changed tofu-db -> triggers storage backup + rollback test.
        let (a3, s3, sz3, _fe3, fes3, fesz3, bins3) = build_release_fixture(
            tmp.path(),
            "0.21.0",
            "#!/bin/sh\necho db-2\n",
            "console.log('ui-3');",
        );
        let m3 = manifest_for(
            "0.21.0",
            "tofu-0.21.0.tar.zst",
            &s3,
            sz3,
            "tofu-frontend-0.21.0.tar.zst",
            &fes3,
            fesz3,
            bins3,
        );
        let plan3 = store
            .plan_update(&m3, &host, "0.20.1", &st2.machine_id, false, false)
            .unwrap();
        match &plan3 {
            UpdatePlan::FullRelease {
                storage_engine_changed,
                ..
            } => assert!(storage_engine_changed),
            other => panic!("expected FullRelease, got {other:?}"),
        }
        let backup = store
            .backup_tofudb_before_upgrade("0.20.1", "0.21.0")
            .unwrap()
            .expect("backup created");
        assert_eq!(fs::read(backup.join("CONTROL")).unwrap(), b"db-v1");

        store
            .stage_full_release_from_archive(
                &m3,
                "linux-x86_64-musl",
                &m3.platforms["linux-x86_64-musl"],
                &a3,
                &s3,
                ArchiveCompression::Zstd,
                Some(&key.key_id()),
                true,
            )
            .unwrap();
        let st3 = store.activate_slot("0.21.0").unwrap();
        assert_eq!(st3.active_version.as_deref(), Some("0.21.0"));
        assert_eq!(st3.previous_version.as_deref(), Some("0.20.1"));

        // Simulate post-activation health failure -> instant rollback to 0.20.1.
        let rolled = store.rollback_to_previous("health probe timeout").unwrap();
        assert_eq!(rolled.active_version.as_deref(), Some("0.20.1"));
        assert_eq!(
            rolled.last_rollback.as_ref().unwrap().from_version,
            "0.21.0"
        );
        assert_eq!(
            fs::read_to_string(store.active_slot_dir().unwrap().join("VERSION")).unwrap(),
            "0.20.1\n"
        );
        // Persistent user data stays untouched throughout.
        assert_eq!(
            fs::read(install_root.join("data/tofudb-authority/CONTROL")).unwrap(),
            b"db-v1"
        );
    }

    #[test]
    fn corrupt_binary_or_missing_vite_asset_fails_preflight_without_touching_current() {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let store = ReleaseSlotStore::new(&install_root);

        let bad_tree = tmp.path().join("bad-tree");
        fs::create_dir_all(bad_tree.join("static/vite")).unwrap();
        fs::write(bad_tree.join("VERSION"), "0.99.0\n").unwrap();
        fs::write(
            bad_tree.join("static/vite/manifest.json"),
            r#"{"frontend/src/main.ts":{"file":"assets/missing.js","isEntry":true}}"#,
        )
        .unwrap();
        make_executable(&bad_tree.join("bin/tofu"), "#!/bin/sh\nexit 1\n");
        make_executable(&bad_tree.join("bin/tofu-server"), "#!/bin/sh\nexit 0\n");
        make_executable(&bad_tree.join("bin/tofu-db"), "#!/bin/sh\nexit 0\n");

        let archive = tmp.path().join("bad.tar.zst");
        let (sha, size) =
            pack_directory_tar(&bad_tree, &archive, ArchiveCompression::Zstd).unwrap();
        let m = manifest_for(
            "0.99.0",
            "bad.tar.zst",
            &sha,
            size,
            "fe.tar.zst",
            &"f".repeat(64),
            10,
            BTreeMap::new(),
        );
        let err = store
            .stage_full_release_from_archive(
                &m,
                "linux-x86_64-musl",
                &m.platforms["linux-x86_64-musl"],
                &archive,
                &sha,
                ArchiveCompression::Zstd,
                None,
                true,
            )
            .unwrap_err();
        assert!(matches!(err, ReleaseError::Slot(_)));
        assert!(store.active_slot_dir().is_none());
        assert!(store.installed_versions().is_empty());
    }

    #[test]
    fn frontend_only_delta_works_without_slot_metadata_and_never_mutates_base_index() {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let store = ReleaseSlotStore::new(&install_root);
        let host = HostPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            is_musl: false,
            glibc_version: Some((2, 35)),
        };

        let (a1, s1, sz1, _fe1, fes1, fesz1, bins1) = build_release_fixture(
            tmp.path(),
            "0.30.0",
            "#!/bin/sh\necho db-1\n",
            "console.log('ui-1');",
        );
        let m1 = manifest_for(
            "0.30.0",
            "tofu-0.30.0.tar.zst",
            &s1,
            sz1,
            "tofu-frontend-0.30.0.tar.zst",
            &fes1,
            fesz1,
            bins1.clone(),
        );
        store
            .stage_full_release_from_archive(
                &m1,
                "linux-x86_64-musl",
                &m1.platforms["linux-x86_64-musl"],
                &a1,
                &s1,
                ArchiveCompression::Zstd,
                None,
                true,
            )
            .unwrap();
        let st1 = store.activate_slot("0.30.0").unwrap();
        let slot1 = store.slot_dir("0.30.0").unwrap();
        fs::write(slot1.join("index.html"), "<html>v0.30.0</html>").unwrap();
        // Remove release-slot.json to simulate a legacy/manual slot without metadata.
        fs::remove_file(slot1.join(RELEASE_SLOT_FILE)).unwrap();

        let fe_tree = tmp.path().join("fe-v2");
        fs::create_dir_all(fe_tree.join("static/vite/assets")).unwrap();
        fs::write(
            fe_tree.join("static/vite/manifest.json"),
            r#"{"frontend/src/main.ts":{"file":"assets/app-v2.js","isEntry":true}}"#,
        )
        .unwrap();
        fs::write(fe_tree.join("static/vite/assets/app-v2.js"), "/* ui-v2 */").unwrap();
        fs::write(fe_tree.join("index.html"), "<html>v0.30.1-delta</html>").unwrap();
        let fe_archive = tmp.path().join("fe2.tar.zst");
        let (fe_sha, fe_sz) =
            pack_directory_tar(&fe_tree, &fe_archive, ArchiveCompression::Zstd).unwrap();

        let m2 = manifest_for(
            "0.30.1",
            "unused-v2.tar.zst",
            &"2".repeat(64),
            999,
            "fe2.tar.zst",
            &fe_sha,
            fe_sz,
            bins1,
        );
        let plan = store
            .plan_update(&m2, &host, "0.30.0", &st1.machine_id, false, false)
            .unwrap();
        let UpdatePlan::FrontendOnly {
            base_slot,
            platform_key,
            ..
        } = plan
        else {
            panic!(
                "expected FrontendOnly fallback via on-disk binary digest hashing, got {plan:?}"
            );
        };

        store
            .stage_frontend_only_from_archive(
                &m2,
                &platform_key,
                &base_slot,
                &fe_archive,
                &fe_sha,
                ArchiveCompression::Zstd,
                None,
            )
            .unwrap();
        store.activate_slot("0.30.1").unwrap();

        assert_eq!(
            fs::read_to_string(install_root.join("index.html")).unwrap(),
            "<html>v0.30.1-delta</html>"
        );
        // Base slot index.html must remain completely untouched for clean rollback!
        assert_eq!(
            fs::read_to_string(slot1.join("index.html")).unwrap(),
            "<html>v0.30.0</html>"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_probe_command_drains_caps_kills_and_closes_stdin() {
        let cap = crate::network_auth::sync_http::MAX_HEADER_BYTES;

        // 1. `cat` gets immediate EOF on stdin even if caller asked for `Stdio::piped()`.
        let mut cat_cmd = Command::new("/bin/sh");
        cat_cmd.args(["-c", "cat"]).stdin(Stdio::piped());
        let cat_out = run_bounded_probe_command(&mut cat_cmd, Duration::from_secs(2))
            .expect("cat must receive immediate EOF on stdin");
        assert!(cat_out.status.success());
        assert!(cat_out.stdout.is_empty());
        assert!(cat_out.stderr.is_empty());

        // 2. Child emitting >256 KiB on both stdout and stderr neither deadlocks nor exceeds cap.
        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'o'; \
             dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'e' >&2",
        ]);
        let chatty_out = run_bounded_probe_command(&mut chatty, Duration::from_secs(10))
            .expect("chatty probe must not deadlock");
        assert!(chatty_out.status.success());
        assert_eq!(chatty_out.stdout.len(), cap);
        assert_eq!(chatty_out.stderr.len(), cap);
        assert!(chatty_out.stdout.iter().all(|&b| b == b'o'));
        assert!(chatty_out.stderr.iter().all(|&b| b == b'e'));

        // 3. Failing `run_bounded_version_probe` emitting >256 KiB does not deadlock and caps stderr.
        let tmp = TempDir::new().unwrap();
        let noisy_bin = tmp.path().join("noisy-tofu");
        make_executable(
            &noisy_bin,
            "#!/bin/sh\n\
             dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'o'\n\
             dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'e' >&2\n\
             exit 1\n",
        );
        let probe_err = run_bounded_version_probe(&noisy_bin, tmp.path())
            .expect_err("non-zero version probe must fail");
        let msg = probe_err.to_string();
        assert!(
            msg.contains("exited") && msg.len() <= cap + 256,
            "unexpected version probe error length {}: {}",
            msg.len(),
            &msg[..msg.len().min(120)]
        );

        // 4. Hung child (including a leaked grandchild holding pipe fds) is killed promptly.
        let mut hung = Command::new("/bin/sh");
        hung.args(["-c", "sleep 5 & sleep 5"]);
        let start = Instant::now();
        let err = run_bounded_probe_command(&mut hung, Duration::from_millis(100))
            .expect_err("hung child must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "hung child/grandchild blocked timeout return for {:?}",
            start.elapsed()
        );

        // 4b. Normal-exit child leaving a leaked grandchild holding pipe fds stays bounded by timeout.
        let mut leaked = Command::new("/bin/sh");
        leaked.args(["-c", "sleep 5 & exit 0"]);
        let leaked_start = Instant::now();
        let leaked_out = run_bounded_probe_command(&mut leaked, Duration::from_millis(100))
            .expect("exited child with leaked grandchild must still return");
        assert!(leaked_out.status.success());
        assert!(
            leaked_start.elapsed() < Duration::from_secs(3),
            "leaked grandchild blocked pipe drain for {:?}",
            leaked_start.elapsed()
        );

        // 5. Overflowing timeout is rejected without panicking.
        let mut noop = Command::new("/bin/sh");
        noop.args(["-c", "true"]);
        let overflow_err = run_bounded_probe_command(&mut noop, Duration::MAX)
            .expect_err("Duration::MAX timeout must be rejected");
        assert_eq!(overflow_err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn w32_slots_reject_symlinks_fifos_and_oversized_metadata() {
        use crate::json_store::{test_make_fifo, test_run_nonblocking};
        use std::os::unix::fs::symlink;
        use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

        let tmp = TempDir::new().unwrap();
        let oversize = (MAX_FRAME_BODY_BYTES + 1) as u64;
        let make_sparse = |p: &Path| {
            File::create(p).unwrap().set_len(oversize).unwrap();
        };

        // 1 & 2. load_or_init_state and active_slot_dir.
        let root = tmp.path().join("install");
        fs::create_dir_all(root.join("releases/1.2.3")).unwrap();
        let store = ReleaseSlotStore::new(&root);
        let mut valid_state = ReleaseInstallState::fresh();
        valid_state.machine_id = "victim-machine".into();
        valid_state.active_version = Some("1.2.3".into());
        let state_target = tmp.path().join("state-target.json");
        fs::write(&state_target, serde_json::to_vec(&valid_state).unwrap()).unwrap();
        symlink(&state_target, store.state_path()).unwrap();
        assert!(matches!(
            store.load_or_init_state(),
            Err(ReleaseError::Io(_))
        ));
        assert_eq!(store.active_slot_dir(), None);

        fs::remove_file(store.state_path()).unwrap();
        let state_fifo = store.state_path();
        test_make_fifo(&state_fifo);
        let root_bg = root.clone();
        let fifo_res = test_run_nonblocking(&state_fifo, "load_or_init_state", move || {
            let s = ReleaseSlotStore::new(&root_bg);
            (s.load_or_init_state(), s.active_slot_dir())
        });
        assert!(matches!(fifo_res.0, Err(ReleaseError::Io(_))));
        assert_eq!(fifo_res.1, None);

        fs::remove_file(store.state_path()).unwrap();
        make_sparse(&store.state_path());
        match store.load_or_init_state() {
            Err(ReleaseError::Io(msg)) => assert!(msg.contains("exceeds maximum size"), "{msg}"),
            other => panic!("expected oversize Io error, got {other:?}"),
        }
        let mut big_state = serde_json::to_vec(&valid_state).unwrap();
        let suffix = big_state.pop().unwrap();
        big_state.resize(MAX_FRAME_BODY_BYTES, b' ');
        big_state.push(suffix);
        fs::write(store.state_path(), &big_state).unwrap();
        assert_eq!(store.active_slot_dir(), None);

        // 3. preflight_slot VERSION.
        let slot = tmp.path().join("slot");
        fs::create_dir(&slot).unwrap();
        let ver_target = tmp.path().join("ver-target");
        fs::write(&ver_target, "1.2.3\n").unwrap();
        symlink(&ver_target, slot.join("VERSION")).unwrap();
        match preflight_slot(&slot, "1.2.3", false) {
            Err(ReleaseError::Slot(msg)) => assert!(msg.contains("VERSION"), "{msg}"),
            other => panic!("expected VERSION rejection, got {other:?}"),
        }
        fs::remove_file(slot.join("VERSION")).unwrap();
        let ver_fifo = slot.join("VERSION");
        test_make_fifo(&ver_fifo);
        let slot_bg = slot.clone();
        let ver_res = test_run_nonblocking(&ver_fifo, "preflight_slot VERSION", move || {
            preflight_slot(&slot_bg, "1.2.3", false)
        });
        assert!(matches!(ver_res, Err(ReleaseError::Slot(m)) if m.contains("VERSION")));
        fs::remove_file(&ver_fifo).unwrap();
        make_sparse(&slot.join("VERSION"));
        match preflight_slot(&slot, "1.2.3", false) {
            Err(ReleaseError::Slot(msg)) => {
                assert!(msg.contains("exceeds maximum size"), "{msg}");
            }
            other => panic!("expected oversize VERSION error, got {other:?}"),
        }

        // 4. validate_packaged_vite_manifest.
        let vite_dir = slot.join("static/vite");
        fs::create_dir_all(vite_dir.join("assets")).unwrap();
        fs::write(vite_dir.join("assets/main.js"), "ok").unwrap();
        let manifest_target = tmp.path().join("manifest-target.json");
        fs::write(
            &manifest_target,
            r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
        )
        .unwrap();
        let manifest_path = vite_dir.join("manifest.json");
        symlink(&manifest_target, &manifest_path).unwrap();
        assert!(validate_packaged_vite_manifest(&slot).is_err());
        fs::remove_file(&manifest_path).unwrap();
        test_make_fifo(&manifest_path);
        let slot_bg = slot.clone();
        let man_res = test_run_nonblocking(
            &manifest_path,
            "validate_packaged_vite_manifest",
            move || validate_packaged_vite_manifest(&slot_bg),
        );
        assert!(man_res.is_err());
        fs::remove_file(&manifest_path).unwrap();
        make_sparse(&manifest_path);
        match validate_packaged_vite_manifest(&slot) {
            Err(ReleaseError::Slot(msg)) => {
                assert!(msg.contains("exceeds maximum size"), "{msg}");
            }
            other => panic!("expected oversize manifest error, got {other:?}"),
        }

        // 5. read_slot_metadata.
        let meta = ReleaseSlotMetadata {
            schema: RELEASE_SLOT_SCHEMA.into(),
            version: "1.2.3".into(),
            tag: "v1.2.3".into(),
            channel: ReleaseChannel::Stable,
            platform: "linux-x86_64".into(),
            git_commit: None,
            frontend_sha256: None,
            verified_key_id: None,
            installed_at_unix: 1,
            binaries: BTreeMap::new(),
        };
        let meta_target = tmp.path().join("meta-target.json");
        fs::write(&meta_target, serde_json::to_vec(&meta).unwrap()).unwrap();
        let meta_path = slot.join(RELEASE_SLOT_FILE);
        symlink(&meta_target, &meta_path).unwrap();
        assert!(matches!(
            read_slot_metadata(&slot),
            Err(ReleaseError::Io(_))
        ));
        fs::remove_file(&meta_path).unwrap();
        test_make_fifo(&meta_path);
        let slot_bg = slot.clone();
        let meta_res = test_run_nonblocking(&meta_path, "read_slot_metadata", move || {
            read_slot_metadata(&slot_bg)
        });
        assert!(matches!(meta_res, Err(ReleaseError::Io(_))));
        fs::remove_file(&meta_path).unwrap();
        make_sparse(&meta_path);
        match read_slot_metadata(&slot) {
            Err(ReleaseError::Io(msg)) => assert!(msg.contains("exceeds maximum size"), "{msg}"),
            other => panic!("expected oversize metadata error, got {other:?}"),
        }

        // 6. write_file_atomic refuses symlink targets.
        let victim = tmp.path().join("victim");
        fs::write(&victim, b"keep").unwrap();
        let write_link = tmp.path().join("write-link");
        symlink(&victim, &write_link).unwrap();
        assert!(matches!(
            write_file_atomic(&write_link, b"clobber"),
            Err(ReleaseError::Io(_))
        ));
        assert!(fs::symlink_metadata(&write_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
    }
}
