//! Signed binary release check, streaming resumable multi-mirror download,
//! delta frontend hot-swap, and atomic versioned-slot rollback for packaged
//! (non-git) Tofu installations.
//!
//! All outbound HTTP/HTTPS requests flow through Tofu's shared network client
//! (`http_client::request_bytes` and `http_client::shared_reqwest_client_for_url_async`).
//! Local `file://` URLs are supported for air-gapped mirrors and deterministic
//! integration tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tofu_core_utils::self_update::{
    DownloadChoice, HostPlatform, ReleaseChannel, ReleaseManifest, ReleaseSlotStore,
    TrustedReleaseKeys, UpdatePlan,
};
use tokio::io::AsyncWriteExt;

use crate::push::hub::PushHub;
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded,
    BoundedReadError,
};
use crate::routes::http_client::{request_bytes, shared_reqwest_client_for_url_async};

const MANIFEST_TIMEOUT_SECS: u64 = 15;
const MANIFEST_MAX_BYTES: usize = 2 * 1024 * 1024;
const SIGNATURE_MAX_BYTES: usize = 16 * 1024;
const DOWNLOAD_TIMEOUT_SECS: u64 = 900;

#[derive(Clone, Debug)]
pub(crate) struct ReleaseCheckProjection {
    pub version: String,
    pub tag: String,
    pub channel: String,
    pub platform: String,
    pub update_available: bool,
    pub can_apply: bool,
    pub strategy: String,
    pub requires_restart: bool,
    pub download_bytes: u64,
    pub artifact_file: Option<String>,
    pub compression: Option<String>,
    pub signature_verified: bool,
    pub verified_key_id: Option<String>,
    pub manifest_url: String,
    pub rollout_percent: u8,
    pub staged_version: Option<String>,
    pub previous_version: Option<String>,
    pub rollback_available: bool,
    pub last_rollback: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct AppliedReleaseOutcome {
    pub changed: bool,
    pub needs_restart: bool,
    pub hot_reloaded: bool,
    pub staged_only: bool,
    pub new_version: String,
    pub strategy: String,
    pub detail: String,
    pub verified_key_id: Option<String>,
    pub storage_backup: Option<String>,
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(crate) fn is_signed_release_install(project_root: &Path) -> bool {
    ReleaseSlotStore::new(project_root).is_packaged_install()
        || env_non_empty("TOFU_RELEASE_MANIFEST_URL").is_some()
}

fn resolve_channel(explicit: Option<ReleaseChannel>, saved: ReleaseChannel) -> ReleaseChannel {
    if let Some(ch) = explicit {
        return ch;
    }
    if let Some(raw) = env_non_empty("TOFU_UPDATE_CHANNEL") {
        if let Some(ch) = ReleaseChannel::parse(&raw) {
            return ch;
        }
    }
    saved
}

fn candidate_manifest_urls(update_repo: &str, channel: ReleaseChannel) -> Vec<String> {
    let mut urls = Vec::new();
    let filename = channel.manifest_filename();
    if let Some(explicit) = env_non_empty("TOFU_RELEASE_MANIFEST_URL") {
        urls.push(explicit);
    }
    if let Some(base) = env_non_empty("TOFU_RELEASES_BASE") {
        let base = base.trim_end_matches('/');
        urls.push(format!("{base}/latest/download/{filename}"));
    }
    urls.push(format!(
        "https://github.com/{update_repo}/releases/latest/download/{filename}"
    ));
    urls
}

fn file_url_to_path(url: &str) -> Option<PathBuf> {
    url.strip_prefix("file://").map(PathBuf::from)
}

async fn fetch_small_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(path) = file_url_to_path(url) {
        let display = path.display().to_string();
        return crate::spawn_blocking(move || read_regular_nofollow_bounded(&path, max_bytes))
            .await
            .map_err(|e| format!("{display}: {e}"))?
            .map_err(|e| match e {
                BoundedReadError::TooLarge { limit } => {
                    format!("{display} exceeds {limit}-byte bound")
                }
                other => format!("{display}: {other}"),
            });
    }
    let response = request_bytes(
        "GET",
        url,
        &[("User-Agent".to_owned(), "tofu-release-updater".to_owned())],
        None,
        MANIFEST_TIMEOUT_SECS,
        true,
        max_bytes,
    )
    .await
    .map_err(|e| e.detail)?;
    if response.status != 200 {
        return Err(format!("HTTP {} from {url}", response.status));
    }
    Ok(response.body)
}

struct VerifiedRemoteManifest {
    manifest: ReleaseManifest,
    source_url: String,
    verified_key_id: String,
}

async fn fetch_verified_manifest(
    update_repo: &str,
    channel: ReleaseChannel,
) -> Result<VerifiedRemoteManifest, (String, String)> {
    let env_keys = env_non_empty("TOFU_RELEASE_PUBLIC_KEYS");
    let trusted = TrustedReleaseKeys::load_with_overrides(None, env_keys.as_deref())
        .map_err(|e| ("parse".to_owned(), e.to_string()))?;
    let urls = candidate_manifest_urls(update_repo, channel);
    let mut errors = Vec::new();

    for url in urls {
        let raw = match fetch_small_bytes(&url, MANIFEST_MAX_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
        };
        let manifest = match ReleaseManifest::parse_bytes(&raw) {
            Ok(m) => m,
            Err(err) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
        };
        let sig_url = format!("{url}.sig");
        let sig_bytes = match fetch_small_bytes(&sig_url, SIGNATURE_MAX_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                errors.push(format!("{sig_url}: {err}"));
                continue;
            }
        };
        let key_id = trusted.verify_manifest(&raw, &sig_bytes).map_err(|err| {
            (
                "signature".to_owned(),
                format!("release signature verification failed for {url}: {err}"),
            )
        })?;
        return Ok(VerifiedRemoteManifest {
            manifest,
            source_url: url,
            verified_key_id: key_id,
        });
    }

    Err((
        "network".to_owned(),
        format!("no verified release manifest found: {}", errors.join("; ")),
    ))
}

pub(crate) async fn check_signed_release(
    project_root: &Path,
    current_version: &str,
    update_repo: &str,
    channel_override: Option<ReleaseChannel>,
    force_rollout: bool,
) -> Result<ReleaseCheckProjection, (String, String)> {
    let store = ReleaseSlotStore::new(project_root);
    let state = store
        .load_or_init_state()
        .map_err(|e| ("parse".to_owned(), e.to_string()))?;
    let channel = resolve_channel(channel_override, state.channel);
    let host = HostPlatform::detect();
    let effective_current = store
        .active_slot_metadata()
        .map(|m| m.version)
        .unwrap_or_else(|| current_version.to_owned());

    let verified = fetch_verified_manifest(update_repo, channel).await?;
    let plan = store
        .plan_update(
            &verified.manifest,
            &host,
            &effective_current,
            &state.machine_id,
            force_rollout,
            false,
        )
        .map_err(|e| ("parse".to_owned(), e.to_string()))?;

    let (download_bytes, artifact_file, compression) = match &plan {
        UpdatePlan::FrontendOnly { frontend, .. } => {
            let c = frontend.select(true);
            (
                c.size,
                Some(c.file),
                Some(c.compression.as_str().to_owned()),
            )
        }
        UpdatePlan::FullRelease { platform, .. } => {
            let c = platform.select(true);
            (
                c.size,
                Some(c.file),
                Some(c.compression.as_str().to_owned()),
            )
        }
        _ => (0, None, None),
    };
    let update_available = matches!(
        plan,
        UpdatePlan::FrontendOnly { .. } | UpdatePlan::FullRelease { .. }
    );

    Ok(ReleaseCheckProjection {
        version: verified.manifest.version,
        tag: verified.manifest.tag,
        channel: channel.as_str().to_owned(),
        platform: host.primary_target(),
        update_available,
        can_apply: update_available,
        strategy: plan.strategy_name().to_owned(),
        requires_restart: plan.requires_restart(),
        download_bytes,
        artifact_file,
        compression,
        signature_verified: true,
        verified_key_id: Some(verified.verified_key_id),
        manifest_url: verified.source_url,
        rollout_percent: verified.manifest.rollout_percent,
        staged_version: state.staged_version,
        previous_version: state.previous_version.clone(),
        rollback_available: state.previous_version.is_some(),
        last_rollback: state
            .last_rollback
            .as_ref()
            .and_then(|r| serde_json::to_value(r).ok())
            .unwrap_or(Value::Null),
    })
}

fn emit_stage(push_hub: Option<&Arc<PushHub>>, task_id: &str, owner_id: &str, frame: Value) {
    let Some(hub) = push_hub else {
        return;
    };
    if let Ok(text) = serde_json::to_string(&frame) {
        hub.deliver("update", task_id, owner_id, None, Arc::from(text));
    }
}

fn create_update_staging_dir(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn open_download_part_file(part_path: &Path, append: bool) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let mode_flag = if append {
            OFlags::APPEND
        } else {
            OFlags::TRUNC
        };
        let fd = open(
            part_path,
            OFlags::CREATE
                | OFlags::WRONLY
                | mode_flag
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|err| match err {
            rustix::io::Errno::LOOP => std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "download part path must not be a symlink",
            ),
            rustix::io::Errno::ISDIR | rustix::io::Errno::NXIO => std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "download part path must be a regular file",
            ),
            other => other.into(),
        })?;
        fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        if let Ok(meta) = fs::symlink_metadata(part_path) {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "download part path must not be a symlink",
                ));
            }
            if !meta.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "download part path must be a regular file",
                ));
            }
        }
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(part_path)?
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "download part path must be a regular file",
        ));
    }
    Ok(file)
}

fn copy_local_release_artifact(
    src: &Path,
    part_path: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<u64, String> {
    use std::io::{Read as _, Write as _};

    let reject_dest_symlink = || -> Result<(), String> {
        match fs::symlink_metadata(dest) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Err(format!("refusing to replace symlink at {}", dest.display()))
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("inspect {}: {err}", dest.display())),
        }
    };
    reject_dest_symlink()?;
    let mut reader = open_regular_nofollow(src).map_err(|e| e.to_string())?;
    if max_bytes > 0 {
        let src_meta = reader.metadata().map_err(|e| e.to_string())?;
        if src_meta.len() > max_bytes {
            return Err(format!("{} exceeds {max_bytes}-byte bound", src.display()));
        }
    }
    let mut writer = open_download_part_file(part_path, false)
        .map_err(|e| format!("open {}: {e}", part_path.display()))?;
    let copy_res = (|| -> Result<u64, String> {
        let copied = if max_bytes > 0 {
            let copied = std::io::copy(
                &mut std::io::Read::by_ref(&mut reader).take(max_bytes),
                &mut writer,
            )
            .map_err(|e| e.to_string())?;
            let mut extra = Vec::with_capacity(1);
            reader
                .take(1)
                .read_to_end(&mut extra)
                .map_err(|e| e.to_string())?;
            if !extra.is_empty() {
                return Err(format!("{} exceeds {max_bytes}-byte bound", src.display()));
            }
            copied
        } else {
            std::io::copy(&mut reader, &mut writer).map_err(|e| e.to_string())?
        };
        writer.flush().map_err(|e| format!("flush: {e}"))?;
        Ok(copied)
    })();
    drop(writer);
    let copied = match copy_res {
        Ok(copied) => copied,
        Err(err) => {
            let _ = fs::remove_file(part_path);
            return Err(err);
        }
    };
    if let Err(err) = reject_dest_symlink() {
        let _ = fs::remove_file(part_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(part_path, dest) {
        let _ = fs::remove_file(part_path);
        return Err(format!("finalize {}: {err}", dest.display()));
    }
    Ok(copied)
}

async fn download_streaming_resumable(
    urls: &[String],
    choice: &DownloadChoice,
    dest: &Path,
    push_hub: Option<&Arc<PushHub>>,
    task_id: &str,
    owner_id: &str,
) -> Result<String, String> {
    let part_path = dest.with_extension("part");
    let mut errors = Vec::new();

    for url in urls {
        if let Some(src) = file_url_to_path(url) {
            let part = part_path.clone();
            let dest_owned = dest.to_path_buf();
            let max_bytes = choice.size;
            let res = crate::spawn_blocking(move || {
                copy_local_release_artifact(&src, &part, &dest_owned, max_bytes)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|inner| inner);
            match res {
                Ok(copied) => {
                    emit_stage(
                        push_hub,
                        task_id,
                        owner_id,
                        json!({
                            "channel": "update",
                            "taskId": task_id,
                            "type": "stage",
                            "stage": "fetch",
                            "status": "done",
                            "pct": 100,
                            "loaded": copied,
                            "total": copied,
                            "detail": format!("Downloaded {}", choice.file),
                        }),
                    );
                    return Ok(url.clone());
                }
                Err(err) => {
                    errors.push(format!("{url}: {err}"));
                    continue;
                }
            }
        }

        let parsed = match url::Url::parse(url) {
            Ok(u) => u,
            Err(err) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
        };
        let client = match shared_reqwest_client_for_url_async(&parsed, true).await {
            Ok(c) => c,
            Err(err) => {
                errors.push(format!("{url}: {}", err.detail));
                continue;
            }
        };

        let existing_len = tokio::fs::metadata(&part_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let resume_from = if existing_len > 0 && existing_len < choice.size {
            existing_len
        } else {
            let _ = tokio::fs::remove_file(&part_path).await;
            0
        };

        let mut req = client
            .get(parsed)
            .header(reqwest::header::USER_AGENT, "tofu-release-updater");
        if resume_from > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
        }

        let resp = match tokio::time::timeout(
            std::time::Duration::from_secs(DOWNLOAD_TIMEOUT_SECS),
            req.send(),
        )
        .await
        {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                errors.push(format!("{url}: {err}"));
                continue;
            }
            Err(_) => {
                errors.push(format!("{url}: download timed out"));
                continue;
            }
        };
        if !(resp.status().is_success() || resp.status() == reqwest::StatusCode::PARTIAL_CONTENT) {
            errors.push(format!("{url}: HTTP {}", resp.status()));
            continue;
        }
        let append = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT && resume_from > 0;
        let open_path = part_path.clone();
        let std_out = crate::spawn_blocking(move || open_download_part_file(&open_path, append))
            .await
            .map_err(|e| format!("open {}: {e}", part_path.display()))?
            .map_err(|e| format!("open {}: {e}", part_path.display()))?;
        let mut out = tokio::fs::File::from_std(std_out);

        let mut loaded = if append { resume_from } else { 0 };
        let total = choice.size.max(resp.content_length().unwrap_or(0) + loaded);
        let started = Instant::now();
        let mut last_emit = Instant::now();
        let mut stream = resp.bytes_stream();
        let mut failed = None;

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if let Err(err) = out.write_all(&bytes).await {
                        failed = Some(format!("write {}: {err}", part_path.display()));
                        break;
                    }
                    loaded = loaded.saturating_add(bytes.len() as u64);
                    if last_emit.elapsed().as_millis() >= 250 {
                        last_emit = Instant::now();
                        let elapsed = started.elapsed().as_secs_f64().max(0.001);
                        let speed = (loaded as f64 / elapsed) as u64;
                        let pct = if total > 0 {
                            ((loaded as f64 * 100.0) / total as f64).min(100.0)
                        } else {
                            0.0
                        };
                        emit_stage(
                            push_hub,
                            task_id,
                            owner_id,
                            json!({
                                "channel": "update",
                                "taskId": task_id,
                                "type": "stage",
                                "stage": "fetch",
                                "status": "active",
                                "pct": pct,
                                "loaded": loaded,
                                "total": total,
                                "speed": speed,
                                "detail": format!(
                                    "{:.1} / {:.1} MiB",
                                    loaded as f64 / (1024.0 * 1024.0),
                                    total as f64 / (1024.0 * 1024.0)
                                ),
                            }),
                        );
                    }
                }
                Err(err) => {
                    failed = Some(format!("stream from {url} failed: {err}"));
                    break;
                }
            }
        }
        if let Some(err) = failed {
            errors.push(err);
            continue;
        }
        if let Err(err) = out.flush().await {
            errors.push(format!("flush: {err}"));
            continue;
        }
        drop(out);
        tokio::fs::rename(&part_path, dest)
            .await
            .map_err(|e| format!("finalize {}: {e}", dest.display()))?;
        emit_stage(
            push_hub,
            task_id,
            owner_id,
            json!({
                "channel": "update",
                "taskId": task_id,
                "type": "stage",
                "stage": "fetch",
                "status": "done",
                "pct": 100,
                "loaded": loaded,
                "total": total,
                "detail": format!("Downloaded {}", choice.file),
            }),
        );
        return Ok(url.clone());
    }

    Err(format!(
        "failed to download {} across all mirrors: {}",
        choice.file,
        errors.join("; ")
    ))
}

pub(crate) async fn apply_signed_release(
    project_root: &Path,
    current_version: &str,
    update_repo: &str,
    channel_override: Option<ReleaseChannel>,
    force_rollout: bool,
    stage_only: bool,
    push_hub: Option<&Arc<PushHub>>,
    task_id: &str,
    owner_id: &str,
) -> Result<AppliedReleaseOutcome, (String, String)> {
    let store = ReleaseSlotStore::new(project_root);
    let _lock = store
        .lock_exclusive()
        .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
    let mut state = store
        .load_or_init_state()
        .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
    let channel = resolve_channel(channel_override, state.channel);
    let host = HostPlatform::detect();
    let effective_current = store
        .active_slot_metadata()
        .map(|m| m.version)
        .unwrap_or_else(|| current_version.to_owned());

    emit_stage(
        push_hub,
        task_id,
        owner_id,
        json!({
            "channel": "update",
            "taskId": task_id,
            "type": "stage",
            "stage": "fetch",
            "status": "active",
            "detail": "Verifying signed release manifest",
        }),
    );

    let verified = fetch_verified_manifest(update_repo, channel)
        .await
        .map_err(|(_, detail)| ("Update failed".to_owned(), detail))?;
    let plan = store
        .plan_update(
            &verified.manifest,
            &host,
            &effective_current,
            &state.machine_id,
            force_rollout,
            false,
        )
        .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;

    match plan {
        UpdatePlan::UpToDate { current_version } => Ok(AppliedReleaseOutcome {
            changed: false,
            needs_restart: false,
            hot_reloaded: false,
            staged_only: false,
            new_version: current_version,
            strategy: "up_to_date".to_owned(),
            detail: "Already at the latest verified release".to_owned(),
            verified_key_id: Some(verified.verified_key_id),
            storage_backup: None,
        }),
        UpdatePlan::RolloutDeferred {
            current_version,
            target_version,
            rollout_percent,
        } => Ok(AppliedReleaseOutcome {
            changed: false,
            needs_restart: false,
            hot_reloaded: false,
            staged_only: false,
            new_version: current_version,
            strategy: "rollout_deferred".to_owned(),
            detail: format!(
                "v{target_version} is at {rollout_percent}% staged rollout; pass force=true to opt in"
            ),
            verified_key_id: Some(verified.verified_key_id),
            storage_backup: None,
        }),
        UpdatePlan::FrontendOnly {
            target_version,
            platform_key,
            frontend,
            base_slot,
            ..
        } => {
            let choice = frontend.select(true);
            let urls = verified.manifest.artifact_urls(&choice.file, &[]);
            let tmp = create_update_staging_dir("tofu-web-update-fe-")
                .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
            let archive_path = tmp.path().join(&choice.file);

            download_streaming_resumable(
                &urls,
                &choice,
                &archive_path,
                push_hub,
                task_id,
                owner_id,
            )
            .await
            .map_err(|detail| ("Update failed".to_owned(), detail))?;

            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "pull",
                    "status": "active",
                    "detail": "Verifying SHA-256 and staging UI delta slot",
                }),
            );
            let store_clone = store.clone();
            let manifest_clone = verified.manifest.clone();
            let key_id_clone = verified.verified_key_id.clone();
            let sha_clone = choice.sha256.clone();
            let comp = choice.compression;
            let archive_clone = archive_path.clone();
            crate::spawn_blocking(move || {
                store_clone.stage_frontend_only_from_archive(
                    &manifest_clone,
                    &platform_key,
                    &base_slot,
                    &archive_clone,
                    &sha_clone,
                    comp,
                    Some(&key_id_clone),
                )
            })
            .await
            .map_err(|e| ("Update failed".to_owned(), e.to_string()))?
            .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;

            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "pull",
                    "status": "done",
                    "detail": format!("Staged UI slot v{target_version}"),
                }),
            );

            if stage_only {
                state.channel = channel;
                state.staged_version = Some(target_version.clone());
                store
                    .save_state(&state)
                    .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
                emit_stage(
                    push_hub,
                    task_id,
                    owner_id,
                    json!({
                        "channel": "update",
                        "taskId": task_id,
                        "type": "stage",
                        "stage": "deps",
                        "status": "skip",
                        "detail": "Pre-staged without activation",
                    }),
                );
                return Ok(AppliedReleaseOutcome {
                    changed: true,
                    needs_restart: false,
                    hot_reloaded: false,
                    staged_only: true,
                    new_version: target_version,
                    strategy: "frontend_only".to_owned(),
                    detail: "Staged verified frontend-only update".to_owned(),
                    verified_key_id: Some(verified.verified_key_id),
                    storage_backup: None,
                });
            }

            store
                .activate_slot(&target_version)
                .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
            let _ = store.prune_old_slots(1);
            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "deps",
                    "status": "done",
                    "detail": "UI assets hot-swapped (zero restart required)",
                }),
            );
            Ok(AppliedReleaseOutcome {
                changed: true,
                needs_restart: false,
                hot_reloaded: true,
                staged_only: false,
                new_version: target_version,
                strategy: "frontend_only".to_owned(),
                detail: "Verified UI delta hot-swapped into active slot without restart".to_owned(),
                verified_key_id: Some(verified.verified_key_id),
                storage_backup: None,
            })
        }
        UpdatePlan::FullRelease {
            current_version,
            target_version,
            platform_key,
            platform,
            storage_engine_changed,
            ..
        } => {
            let choice = platform.select(true);
            let urls = verified.manifest.artifact_urls(&choice.file, &[]);
            let tmp = create_update_staging_dir("tofu-web-update-")
                .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
            let archive_path = tmp.path().join(&choice.file);

            download_streaming_resumable(
                &urls,
                &choice,
                &archive_path,
                push_hub,
                task_id,
                owner_id,
            )
            .await
            .map_err(|detail| ("Update failed".to_owned(), detail))?;

            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "pull",
                    "status": "active",
                    "detail": "Verifying checksums, extracting, and running binary preflight",
                }),
            );

            let store_clone = store.clone();
            let manifest_clone = verified.manifest.clone();
            let key_id_clone = verified.verified_key_id.clone();
            let sha_clone = choice.sha256.clone();
            let comp = choice.compression;
            let archive_clone = archive_path.clone();
            crate::spawn_blocking(move || {
                store_clone.stage_full_release_from_archive(
                    &manifest_clone,
                    &platform_key,
                    &platform,
                    &archive_clone,
                    &sha_clone,
                    comp,
                    Some(&key_id_clone),
                    true,
                )
            })
            .await
            .map_err(|e| ("Update failed".to_owned(), e.to_string()))?
            .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;

            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "pull",
                    "status": "done",
                    "detail": format!("Verified and preflighted slot v{target_version}"),
                }),
            );

            if stage_only {
                state.channel = channel;
                state.staged_version = Some(target_version.clone());
                store
                    .save_state(&state)
                    .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
                emit_stage(
                    push_hub,
                    task_id,
                    owner_id,
                    json!({
                        "channel": "update",
                        "taskId": task_id,
                        "type": "stage",
                        "stage": "deps",
                        "status": "skip",
                        "detail": "Pre-staged release slot; ready for instant switch",
                    }),
                );
                return Ok(AppliedReleaseOutcome {
                    changed: true,
                    needs_restart: false,
                    hot_reloaded: false,
                    staged_only: true,
                    new_version: target_version,
                    strategy: "full_release".to_owned(),
                    detail: "Staged verified binary release slot".to_owned(),
                    verified_key_id: Some(verified.verified_key_id),
                    storage_backup: None,
                });
            }

            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "deps",
                    "status": "active",
                    "detail": if storage_engine_changed {
                        "Snapshotting TofuDB and activating release slot"
                    } else {
                        "Activating verified release slot"
                    },
                }),
            );
            let storage_backup = if storage_engine_changed {
                let s2 = store.clone();
                let from_v = current_version.clone();
                let to_v = target_version.clone();
                crate::spawn_blocking(move || s2.backup_tofudb_before_upgrade(&from_v, &to_v))
                    .await
                    .map_err(|e| ("Update failed".to_owned(), e.to_string()))?
                    .map_err(|e| ("Update failed".to_owned(), e.to_string()))?
                    .map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };

            store
                .activate_slot(&target_version)
                .map_err(|e| ("Update failed".to_owned(), e.to_string()))?;
            let _ = store.prune_old_slots(1);
            emit_stage(
                push_hub,
                task_id,
                owner_id,
                json!({
                    "channel": "update",
                    "taskId": task_id,
                    "type": "stage",
                    "stage": "deps",
                    "status": "done",
                    "detail": format!("Activated slot v{target_version}; restart to switch live worker"),
                }),
            );
            Ok(AppliedReleaseOutcome {
                changed: true,
                needs_restart: true,
                hot_reloaded: false,
                staged_only: false,
                new_version: target_version,
                strategy: "full_release".to_owned(),
                detail: format!(
                    "Activated verified release v{} (key_id={})",
                    verified.manifest.version, verified.verified_key_id
                ),
                verified_key_id: Some(verified.verified_key_id),
                storage_backup,
            })
        }
    }
}

fn read_project_version_file(project_root: &Path) -> String {
    read_regular_nofollow_to_string_bounded(
        &project_root.join("VERSION"),
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .unwrap_or_default()
    .trim()
    .to_owned()
}

pub(crate) fn rollback_signed_release(
    project_root: &Path,
) -> Result<AppliedReleaseOutcome, (String, String)> {
    let store = ReleaseSlotStore::new(project_root);
    let _lock = store
        .lock_exclusive()
        .map_err(|e| ("Rollback failed".to_owned(), e.to_string()))?;
    let rolled = store
        .rollback_to_previous("operator rollback via /api/v4/update/apply")
        .map_err(|e| ("Rollback failed".to_owned(), e.to_string()))?;
    let target = rolled
        .active_version
        .unwrap_or_else(|| read_project_version_file(project_root));
    Ok(AppliedReleaseOutcome {
        changed: true,
        needs_restart: true,
        hot_reloaded: false,
        staged_only: false,
        new_version: target.clone(),
        strategy: "rollback".to_owned(),
        detail: format!("Rolled back active slot to v{target}; restart to load previous binaries"),
        verified_key_id: None,
        storage_backup: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;
    use tofu_core_utils::self_update::{
        pack_directory_tar, sha256_file_with_len, ArchiveArtifact, ArchiveCompression,
        BinaryDigest, PlatformArtifact, ReleaseSigningKeypair, RELEASE_MANIFEST_SCHEMA,
    };

    fn make_exec(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[tokio::test]
    async fn signed_release_full_install_delta_ui_hotswap_and_rollback() {
        let tmp = TempDir::new().unwrap();
        let mirror = tmp.path().join("mirror");
        let install = tmp.path().join("install");
        fs::create_dir_all(&mirror).unwrap();
        fs::create_dir_all(&install).unwrap();

        let key = ReleaseSigningKeypair::generate().unwrap();
        let host = HostPlatform::detect();
        let platform_key = host.primary_target();

        let build_pkg =
            |ver: &str,
             ui_js: &str,
             db_body: &str,
             reuse_bins: Option<BTreeMap<String, BinaryDigest>>| {
                let tree = tmp.path().join(format!("tree-{ver}"));
                fs::create_dir_all(tree.join("static/vite/assets")).unwrap();
                fs::create_dir_all(tree.join("contracts")).unwrap();
                fs::write(tree.join("VERSION"), format!("{ver}\n")).unwrap();
                fs::write(tree.join("contracts/storage_v2.json"), "{}\n").unwrap();
                fs::write(
                    tree.join("static/vite/manifest.json"),
                    r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
                )
                .unwrap();
                fs::write(tree.join("static/vite/assets/main.js"), ui_js).unwrap();
                make_exec(
                    &tree.join("bin/tofu"),
                    &format!("#!/bin/sh\necho tofu {ver}\n"),
                );
                make_exec(&tree.join("bin/tofu-server"), "#!/bin/sh\necho srv\n");
                make_exec(&tree.join("bin/tofu-db"), db_body);

                let bins = reuse_bins.unwrap_or_else(|| {
                    let mut m = BTreeMap::new();
                    for name in ["tofu", "tofu-server", "tofu-db"] {
                        let (sha, size) =
                            sha256_file_with_len(&tree.join("bin").join(name)).unwrap();
                        m.insert(name.to_owned(), BinaryDigest { sha256: sha, size });
                    }
                    m
                });

                let full_file = format!("tofu-{ver}-{platform_key}.tar.zst");
                let (full_sha, full_size) =
                    pack_directory_tar(&tree, &mirror.join(&full_file), ArchiveCompression::Zstd)
                        .unwrap();

                let fe_tree = tmp.path().join(format!("fe-{ver}"));
                fs::create_dir_all(fe_tree.join("static/vite/assets")).unwrap();
                fs::write(
                    fe_tree.join("static/vite/manifest.json"),
                    r#"{"frontend/src/main.ts":{"file":"assets/main.js","isEntry":true}}"#,
                )
                .unwrap();
                fs::write(fe_tree.join("static/vite/assets/main.js"), ui_js).unwrap();
                let fe_file = format!("tofu-frontend-{ver}.tar.zst");
                let (fe_sha, fe_size) =
                    pack_directory_tar(&fe_tree, &mirror.join(&fe_file), ArchiveCompression::Zstd)
                        .unwrap();

                let manifest = ReleaseManifest {
                    schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
                    version: ver.to_owned(),
                    tag: format!("v{ver}"),
                    channel: ReleaseChannel::Stable,
                    published_at: "2026-12-12T05:00:00Z".to_owned(),
                    git_commit: None,
                    min_supported_version: None,
                    rollout_percent: 100,
                    notes_url: None,
                    mirrors: vec![format!("file://{}", mirror.display())],
                    components: BTreeMap::from([(
                        "frontend".to_owned(),
                        ArchiveArtifact {
                            file: fe_file,
                            sha256: fe_sha,
                            size: fe_size,
                            compression: ArchiveCompression::Zstd,
                            fallback_file: None,
                            fallback_sha256: None,
                            fallback_size: None,
                            fallback_compression: None,
                        },
                    )]),
                    platforms: BTreeMap::from([(
                        platform_key.clone(),
                        PlatformArtifact {
                            file: full_file,
                            sha256: full_sha,
                            size: full_size,
                            compression: ArchiveCompression::Zstd,
                            fallback_file: None,
                            fallback_sha256: None,
                            fallback_size: None,
                            fallback_compression: None,
                            min_glibc: None,
                            binaries: bins.clone(),
                        },
                    )]),
                };
                let manifest_path = mirror.join("release-manifest.json");
                let raw = serde_json::to_vec_pretty(&manifest).unwrap();
                fs::write(&manifest_path, &raw).unwrap();
                let sig = key.sign_manifest_bytes(&raw);
                fs::write(
                    mirror.join("release-manifest.json.sig"),
                    serde_json::to_vec_pretty(&sig).unwrap(),
                )
                .unwrap();
                (manifest_path, bins)
            };

        let (manifest_path, bins1) = build_pkg(
            "1.0.0",
            "console.log('ui-1');",
            "#!/bin/sh\necho db1\n",
            None,
        );
        let manifest_url = format!("file://{}", manifest_path.display());

        // Use explicit trusted key & manifest URL scoped to this test.
        std::env::set_var("TOFU_RELEASE_PUBLIC_KEYS", key.public_hex());
        std::env::set_var("TOFU_RELEASE_MANIFEST_URL", &manifest_url);

        let check1 = check_signed_release(&install, "0.19.4", "rangehow/ToFu", None, false)
            .await
            .unwrap();
        assert!(check1.update_available);
        assert!(check1.signature_verified);
        assert_eq!(check1.strategy, "full_release");

        let applied1 = apply_signed_release(
            &install,
            "0.19.4",
            "rangehow/ToFu",
            None,
            false,
            false,
            None,
            "t1",
            "1",
        )
        .await
        .unwrap();
        assert!(applied1.changed);
        assert!(applied1.needs_restart);
        assert!(!applied1.hot_reloaded);
        assert_eq!(
            fs::read_to_string(install.join("VERSION")).unwrap().trim(),
            "1.0.0"
        );

        // Publish 1.0.1 with identical binaries and new frontend -> fast-path delta hot-swap!
        let _ = build_pkg(
            "1.0.1",
            "console.log('ui-2');",
            "#!/bin/sh\necho db1\n",
            Some(bins1),
        );
        let check2 = check_signed_release(&install, "1.0.0", "rangehow/ToFu", None, false)
            .await
            .unwrap();
        assert!(check2.update_available);
        assert_eq!(check2.strategy, "frontend_only");
        assert!(!check2.requires_restart);

        let applied2 = apply_signed_release(
            &install,
            "1.0.0",
            "rangehow/ToFu",
            None,
            false,
            false,
            None,
            "t2",
            "1",
        )
        .await
        .unwrap();
        assert!(applied2.changed);
        assert!(applied2.hot_reloaded);
        assert!(!applied2.needs_restart);
        assert_eq!(
            fs::read_to_string(install.join("static/vite/assets/main.js")).unwrap(),
            "console.log('ui-2');"
        );

        // Roll back to 1.0.0 cleanly.
        let rolled = rollback_signed_release(&install).unwrap();
        assert!(rolled.changed);
        assert_eq!(rolled.new_version, "1.0.0");
        assert_eq!(
            fs::read_to_string(install.join("static/vite/assets/main.js")).unwrap(),
            "console.log('ui-1');"
        );

        std::env::remove_var("TOFU_RELEASE_PUBLIC_KEYS");
        std::env::remove_var("TOFU_RELEASE_MANIFEST_URL");
    }

    #[tokio::test]
    async fn fetch_small_bytes_enforces_exact_byte_bound() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("manifest.json");
        fs::write(&path, b"12345").unwrap();
        let url = format!("file://{}", path.display());
        assert_eq!(fetch_small_bytes(&url, 5).await.unwrap(), b"12345");
        let err = fetch_small_bytes(&url, 4).await.unwrap_err();
        assert!(err.contains("exceeds 4-byte bound"), "{err}");
    }

    #[tokio::test]
    async fn update_staging_dir_is_0700_and_part_open_hardens_mode_and_specials() {
        for prefix in ["tofu-web-update-fe-", "tofu-web-update-"] {
            let dir = create_update_staging_dir(prefix).expect("create staging dir");
            let path = dir.path().to_path_buf();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("utf-8 staging dir name");
            assert!(name.starts_with(prefix), "unexpected prefix: {name}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::symlink_metadata(&path)
                    .expect("stat staging dir")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700, "staging dir {prefix} must be 0o700");
            }
            drop(dir);
            assert!(!path.exists(), "staging dir must be removed on drop");
        }

        let tmp = TempDir::new().expect("tempdir");
        let part = tmp.path().join("release.part");
        let std_file = open_download_part_file(&part, false).expect("create part");
        #[cfg(unix)]
        {
            use rustix::fs::{fcntl_getfl, OFlags};
            use rustix::io::{fcntl_getfd, FdFlags};
            use std::os::unix::fs::PermissionsExt;

            let mode = fs::symlink_metadata(&part)
                .expect("stat part")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "part file must be created with 0o600");
            assert!(
                fcntl_getfl(&std_file)
                    .expect("getfl")
                    .contains(OFlags::NONBLOCK),
                "part file must be opened with O_NONBLOCK"
            );
            assert!(
                fcntl_getfd(&std_file)
                    .expect("getfd")
                    .contains(FdFlags::CLOEXEC),
                "part file must be opened with O_CLOEXEC"
            );
        }
        let mut async_file = tokio::fs::File::from_std(std_file);
        async_file.write_all(b"hello").await.expect("write part");
        async_file.flush().await.expect("flush part");
        drop(async_file);
        assert_eq!(fs::read(&part).expect("read part"), b"hello");

        let mut append_file =
            tokio::fs::File::from_std(open_download_part_file(&part, true).expect("append part"));
        append_file
            .write_all(b"-world")
            .await
            .expect("append write");
        append_file.flush().await.expect("append flush");
        drop(append_file);
        assert_eq!(fs::read(&part).expect("read appended"), b"hello-world");

        let mut trunc_file =
            tokio::fs::File::from_std(open_download_part_file(&part, false).expect("trunc part"));
        trunc_file.write_all(b"reset").await.expect("trunc write");
        trunc_file.flush().await.expect("trunc flush");
        drop(trunc_file);
        assert_eq!(fs::read(&part).expect("read truncated"), b"reset");

        let dir_part = tmp.path().join("dir.part");
        fs::create_dir(&dir_part).expect("mkdir dir.part");
        assert!(open_download_part_file(&dir_part, false).is_err());
        assert!(open_download_part_file(&dir_part, true).is_err());

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::sync::mpsc;
            use std::time::Duration;

            let target = tmp.path().join("victim.bin");
            fs::write(&target, b"keep-me").expect("write target");
            let live = tmp.path().join("live.part");
            std::os::unix::fs::symlink(&target, &live).expect("symlink live");
            assert!(
                open_download_part_file(&live, false).is_err(),
                "live symlink truncate open must be rejected"
            );
            assert!(
                open_download_part_file(&live, true).is_err(),
                "live symlink append open must be rejected"
            );
            assert_eq!(
                fs::read(&target).expect("read target"),
                b"keep-me",
                "symlink target must not be truncated or modified"
            );

            let missing = tmp.path().join("missing.bin");
            let dangling = tmp.path().join("dangling.part");
            std::os::unix::fs::symlink(&missing, &dangling).expect("symlink dangling");
            assert!(open_download_part_file(&dangling, false).is_err());
            assert!(!missing.exists(), "dangling target must not be created");

            // FIFO without reader and with reader must both be rejected without blocking.
            let fifo = tmp.path().join("pipe.part");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            for append in [false, true] {
                let fifo_path = fifo.clone();
                let (tx, rx) = mpsc::channel();
                let handle = std::thread::spawn(move || {
                    let _ = tx.send(open_download_part_file(&fifo_path, append));
                });
                let res = rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("open_download_part_file must not block on FIFO");
                let _ = handle.join();
                assert!(res.is_err(), "FIFO without reader must be rejected");
            }
            let _reader = open(
                &fifo,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .expect("open fifo reader");
            for append in [false, true] {
                assert!(
                    open_download_part_file(&fifo, append).is_err(),
                    "FIFO with reader must be rejected"
                );
            }
        }
    }

    #[tokio::test]
    async fn update_release_file_urls_and_version_reject_symlink_fifo_and_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        // 1. fetch_small_bytes
        let small = tmp.path().join("small.txt");
        fs::write(&small, b"hello").unwrap();
        assert_eq!(
            fetch_small_bytes(&format!("file://{}", small.display()), 5)
                .await
                .unwrap(),
            b"hello"
        );
        assert!(fetch_small_bytes(&format!("file://{}", small.display()), 4)
            .await
            .is_err());

        // 2. download_streaming_resumable file:// size bound and uncapped choice.size == 0
        let payload = b"0123456789";
        let src = tmp.path().join("artifact.tar.zst");
        fs::write(&src, payload).unwrap();
        let dest_ok = tmp.path().join("out_ok.tar.zst");
        let choice_exact = DownloadChoice {
            file: "artifact.tar.zst".to_owned(),
            sha256: String::new(),
            size: payload.len() as u64,
            compression: ArchiveCompression::Zstd,
        };
        download_streaming_resumable(
            &[format!("file://{}", src.display())],
            &choice_exact,
            &dest_ok,
            None,
            "t1",
            "1",
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&dest_ok).unwrap(), payload);

        let dest_over = tmp.path().join("out_over.tar.zst");
        let choice_small = DownloadChoice {
            file: "artifact.tar.zst".to_owned(),
            sha256: String::new(),
            size: (payload.len() - 1) as u64,
            compression: ArchiveCompression::Zstd,
        };
        assert!(download_streaming_resumable(
            &[format!("file://{}", src.display())],
            &choice_small,
            &dest_over,
            None,
            "t2",
            "1",
        )
        .await
        .is_err());
        assert!(!dest_over.exists());
        assert!(!dest_over.with_extension("part").exists());

        // choice.size == 0 must NOT impose an invented cap.
        let dest_uncapped = tmp.path().join("out_uncapped.tar.zst");
        let choice_zero = DownloadChoice {
            file: "artifact.tar.zst".to_owned(),
            sha256: String::new(),
            size: 0,
            compression: ArchiveCompression::Zstd,
        };
        download_streaming_resumable(
            &[format!("file://{}", src.display())],
            &choice_zero,
            &dest_uncapped,
            None,
            "t3",
            "1",
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&dest_uncapped).unwrap(), payload);

        // 3. read_project_version_file
        let v_root = tmp.path().join("v_ok");
        fs::create_dir_all(&v_root).unwrap();
        assert_eq!(read_project_version_file(&v_root), "");
        fs::write(v_root.join("VERSION"), "2.3.4\n").unwrap();
        assert_eq!(read_project_version_file(&v_root), "2.3.4");
        fs::write(
            v_root.join("VERSION"),
            "1".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1),
        )
        .unwrap();
        assert_eq!(read_project_version_file(&v_root), "");

        #[cfg(unix)]
        {
            let secret = outside.join("secret.bin");
            fs::write(&secret, b"secret").unwrap();

            // fetch_small_bytes symlink & FIFO
            let link_small = tmp.path().join("link_small.txt");
            std::os::unix::fs::symlink(&secret, &link_small).unwrap();
            assert!(
                fetch_small_bytes(&format!("file://{}", link_small.display()), 1024)
                    .await
                    .is_err()
            );
            let fifo_small = tmp.path().join("fifo_small.txt");
            crate::test_fs_helpers::make_fifo(&fifo_small);
            let res = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_small,
                false,
                "fetch_small_bytes FIFO",
                fetch_small_bytes(&format!("file://{}", fifo_small.display()), 1024),
            )
            .await;
            assert!(res.is_err());

            // download_streaming_resumable file:// symlink src, symlink dest, FIFO src
            let link_src = tmp.path().join("link_src.tar.zst");
            std::os::unix::fs::symlink(&src, &link_src).unwrap();
            let dest_sym_src = tmp.path().join("out_sym_src.tar.zst");
            assert!(download_streaming_resumable(
                &[format!("file://{}", link_src.display())],
                &choice_exact,
                &dest_sym_src,
                None,
                "t4",
                "1",
            )
            .await
            .is_err());
            assert!(!dest_sym_src.exists());
            assert!(!dest_sym_src.with_extension("part").exists());

            let victim = outside.join("victim.tar.zst");
            fs::write(&victim, b"keep").unwrap();
            let dest_sym = tmp.path().join("out_sym_dest.tar.zst");
            std::os::unix::fs::symlink(&victim, &dest_sym).unwrap();
            assert!(download_streaming_resumable(
                &[format!("file://{}", src.display())],
                &choice_exact,
                &dest_sym,
                None,
                "t5",
                "1",
            )
            .await
            .is_err());
            assert_eq!(fs::read(&victim).unwrap(), b"keep");
            assert!(!dest_sym.with_extension("part").exists());

            let fifo_src = tmp.path().join("fifo_src.tar.zst");
            crate::test_fs_helpers::make_fifo(&fifo_src);
            let dest_fifo = tmp.path().join("out_fifo.tar.zst");
            let res = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_src,
                false,
                "download_streaming_resumable file:// FIFO",
                download_streaming_resumable(
                    &[format!("file://{}", fifo_src.display())],
                    &choice_exact,
                    &dest_fifo,
                    None,
                    "t6",
                    "1",
                ),
            )
            .await;
            assert!(res.is_err());
            assert!(!dest_fifo.with_extension("part").exists());

            // VERSION symlink & FIFO
            let v_link = tmp.path().join("v_link");
            fs::create_dir_all(&v_link).unwrap();
            let outside_v = outside.join("VERSION");
            fs::write(&outside_v, "9.9.9\n").unwrap();
            std::os::unix::fs::symlink(&outside_v, v_link.join("VERSION")).unwrap();
            assert_eq!(read_project_version_file(&v_link), "");

            let v_fifo = tmp.path().join("v_fifo");
            fs::create_dir_all(&v_fifo).unwrap();
            let fifo_v = v_fifo.join("VERSION");
            crate::test_fs_helpers::make_fifo(&fifo_v);
            let vf = v_fifo.clone();
            let got = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_v,
                false,
                "read_project_version_file FIFO",
                move || read_project_version_file(&vf),
            );
            assert_eq!(got, "");
        }
    }
}
