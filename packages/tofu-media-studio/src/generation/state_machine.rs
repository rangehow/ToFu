//! Durable owner-scoped multimodal generation state machine, crash-consistent
//! atomic job/asset persistence, media magic-byte sniffer, and spend ledger
//! recording (`contracts/media_generation_v1.schema.json`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fs2::FileExt;
use sha2::{Digest, Sha256};
use tofu_contracts::generated_media_generation::{
    MediaAsset, MediaGenerationJob, MediaGenerationStatus, MediaModality,
};

use crate::motion::cinema::budget::{record_spend_and_check_budget, LedgerEntry, MediaSpendKind};

static ASSET_SEQ: AtomicU64 = AtomicU64::new(1);
static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

/// Validate legal state transitions for the persistent async state machine:
/// `queued -> submitting -> rendering -> downloading -> ready | failed | cancelled`.
pub fn can_transition(from: MediaGenerationStatus, to: MediaGenerationStatus) -> bool {
    if from == to {
        // Progress updates inside active states are allowed; terminal states are fenced.
        return !from.is_terminal();
    }
    match from {
        MediaGenerationStatus::Queued => matches!(
            to,
            MediaGenerationStatus::Submitting
                | MediaGenerationStatus::Ready
                | MediaGenerationStatus::Failed
                | MediaGenerationStatus::Cancelled
        ),
        MediaGenerationStatus::Submitting => matches!(
            to,
            MediaGenerationStatus::Rendering
                | MediaGenerationStatus::Downloading
                | MediaGenerationStatus::Ready
                | MediaGenerationStatus::Failed
                | MediaGenerationStatus::Cancelled
        ),
        MediaGenerationStatus::Rendering => matches!(
            to,
            MediaGenerationStatus::Downloading
                | MediaGenerationStatus::Ready
                | MediaGenerationStatus::Failed
                | MediaGenerationStatus::Cancelled
        ),
        MediaGenerationStatus::Downloading => matches!(
            to,
            MediaGenerationStatus::Ready
                | MediaGenerationStatus::Failed
                | MediaGenerationStatus::Cancelled
        ),
        MediaGenerationStatus::Ready
        | MediaGenerationStatus::Failed
        | MediaGenerationStatus::Cancelled => false,
    }
}

/// Advance a generation job through the state machine with monotonic timestamps
/// and terminal fencing.
pub fn transition_job(
    job: &mut MediaGenerationJob,
    next: MediaGenerationStatus,
    progress_percent: Option<u8>,
    stage_message: Option<String>,
    now_ms: i64,
) -> Result<(), String> {
    if !can_transition(job.status, next) {
        return Err(format!(
            "illegal media generation transition: {} -> {}",
            job.status.as_str(),
            next.as_str()
        ));
    }
    job.status = next;
    job.updated_at_ms = now_ms.max(job.updated_at_ms);
    if next == MediaGenerationStatus::Submitting && job.started_at_ms.is_none() {
        job.started_at_ms = Some(job.updated_at_ms);
    }
    if next.is_terminal() {
        job.finished_at_ms = Some(job.updated_at_ms);
    }
    if let Some(pct) = progress_percent {
        job.progress_percent = Some(pct.min(100));
    } else if next == MediaGenerationStatus::Ready {
        job.progress_percent = Some(100);
    }
    if let Some(msg) = stage_message {
        job.stage_message = Some(msg);
    }
    Ok(())
}

/// Generate a collision-free generation identifier (`mgen_<ms>_<seq>`).
pub fn next_generation_id(now_ms: i64) -> String {
    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("mgen_{now_ms}_{pid:x}_{seq:04x}")
}

/// Generate a collision-free asset identifier (`masset_<ms>_<seq>`).
pub fn next_asset_id(now_ms: i64) -> String {
    let seq = ASSET_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("masset_{now_ms}_{pid:x}_{seq:04x}")
}

/// Sniff canonical `(mime_type, file_extension)` from raw bytes, falling back
/// to an optional hint or modality default.
pub fn sniff_media_mime_ext(
    bytes: &[u8],
    modality: MediaModality,
    mime_hint: Option<&str>,
) -> (&'static str, &'static str) {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return ("image/png", ".png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return ("image/jpeg", ".jpg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return ("image/webp", ".webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return ("image/gif", ".gif");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return ("video/mp4", ".mp4");
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return ("video/webm", ".webm");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return ("audio/wav", ".wav");
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return ("audio/mpeg", ".mp3");
    }
    if bytes.starts_with(b"OggS") {
        return ("audio/ogg", ".ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return ("audio/flac", ".flac");
    }
    if let Some(hint) =
        mime_hint.map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
    {
        match hint.as_str() {
            "image/png" => return ("image/png", ".png"),
            "image/jpeg" | "image/jpg" => return ("image/jpeg", ".jpg"),
            "image/webp" => return ("image/webp", ".webp"),
            "video/mp4" => return ("video/mp4", ".mp4"),
            "video/webm" => return ("video/webm", ".webm"),
            "audio/mpeg" | "audio/mp3" => return ("audio/mpeg", ".mp3"),
            "audio/wav" | "audio/x-wav" => return ("audio/wav", ".wav"),
            "audio/ogg" | "audio/opus" => return ("audio/ogg", ".ogg"),
            "audio/flac" => return ("audio/flac", ".flac"),
            "audio/aac" => return ("audio/aac", ".aac"),
            _ => {}
        }
    }
    match modality {
        MediaModality::Image => ("image/png", ".png"),
        MediaModality::Video => ("video/mp4", ".mp4"),
        MediaModality::Music | MediaModality::Speech => ("audio/mpeg", ".mp3"),
    }
}

/// Extract `(width, height)` cheaply from PNG or JPEG headers without full decoding.
pub fn sniff_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG IHDR starts at byte 16.
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // JPEG SOF0/SOF2 marker scan.
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                break;
            }
            let marker = bytes[i + 1];
            i += 2;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            if matches!(marker, 0xC0..=0xC2) && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }
    None
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        ASSET_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Outcome of a lock-fenced job write on [`GenerationStore`].
#[derive(Clone, Debug, PartialEq)]
pub struct JobCommitOutcome {
    pub job: MediaGenerationJob,
    /// `true` strictly for the single caller that transitioned the persisted
    /// job from non-terminal (or absent) into a terminal state.
    pub transitioned_to_terminal: bool,
}

/// Crash-consistent owner-scoped durable store for multimodal generation jobs,
/// binary media assets, and spend ledger entries.
#[derive(Clone, Debug)]
pub struct GenerationStore {
    root: PathBuf,
}

impl GenerationStore {
    pub fn open(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("media_generations"),
        }
    }

    fn owner_dir(&self, owner_user_id: i64) -> PathBuf {
        self.root.join(format!("owner_{owner_user_id}"))
    }

    fn jobs_dir(&self, owner_user_id: i64) -> PathBuf {
        self.owner_dir(owner_user_id).join("jobs")
    }

    fn assets_dir(&self, owner_user_id: i64) -> PathBuf {
        self.owner_dir(owner_user_id).join("assets")
    }

    fn lock_owner_jobs(&self, owner_user_id: i64) -> io::Result<fs::File> {
        let dir = self.jobs_dir(owner_user_id);
        fs::create_dir_all(&dir)?;
        let path = dir.join(".jobs.lock");
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid media generation jobs lock file",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    pub fn save_job(&self, job: &MediaGenerationJob) -> io::Result<()> {
        if !is_safe_id(&job.generation_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid generation_id",
            ));
        }
        let path = self
            .jobs_dir(job.owner_user_id)
            .join(format!("{}.json", job.generation_id));
        let bytes = serde_json::to_vec_pretty(job)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_bytes(&path, &bytes)
    }

    /// Persist `job` under the owner's exclusive job lock unless the on-disk
    /// record is already terminal (in which case the terminal record wins and
    /// `transitioned_to_terminal` is `false`).
    pub fn commit_job(&self, job: &MediaGenerationJob) -> io::Result<JobCommitOutcome> {
        if !is_safe_id(&job.generation_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid generation_id",
            ));
        }
        let _lock = self.lock_owner_jobs(job.owner_user_id)?;
        if let Some(existing) = self.get_job(job.owner_user_id, &job.generation_id)? {
            if existing.status.is_terminal() {
                return Ok(JobCommitOutcome {
                    job: existing,
                    transitioned_to_terminal: false,
                });
            }
        }
        self.save_job(job)?;
        Ok(JobCommitOutcome {
            job: job.clone(),
            transitioned_to_terminal: job.status.is_terminal(),
        })
    }

    /// Atomically load, mutate, and persist an existing job under the owner's
    /// exclusive job lock only when the persisted job is still non-terminal.
    pub fn update_job_if_non_terminal<F>(
        &self,
        owner_user_id: i64,
        generation_id: &str,
        mutate: F,
    ) -> io::Result<Option<JobCommitOutcome>>
    where
        F: FnOnce(&mut MediaGenerationJob),
    {
        if !is_safe_id(generation_id) {
            return Ok(None);
        }
        let _lock = self.lock_owner_jobs(owner_user_id)?;
        let Some(mut existing) = self.get_job(owner_user_id, generation_id)? else {
            return Ok(None);
        };
        if existing.status.is_terminal() {
            return Ok(Some(JobCommitOutcome {
                job: existing,
                transitioned_to_terminal: false,
            }));
        }
        mutate(&mut existing);
        self.save_job(&existing)?;
        Ok(Some(JobCommitOutcome {
            transitioned_to_terminal: existing.status.is_terminal(),
            job: existing,
        }))
    }

    pub fn get_job(
        &self,
        owner_user_id: i64,
        generation_id: &str,
    ) -> io::Result<Option<MediaGenerationJob>> {
        if !is_safe_id(generation_id) {
            return Ok(None);
        }
        let path = self
            .jobs_dir(owner_user_id)
            .join(format!("{generation_id}.json"));
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read(&path)?;
        let job: MediaGenerationJob = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if job.owner_user_id != owner_user_id {
            return Ok(None);
        }
        Ok(Some(job))
    }

    pub fn list_jobs(
        &self,
        owner_user_id: i64,
        modality: Option<MediaModality>,
        status: Option<MediaGenerationStatus>,
        conversation_id: Option<&str>,
        limit: usize,
    ) -> io::Result<(Vec<MediaGenerationJob>, usize)> {
        let dir = self.jobs_dir(owner_user_id);
        if !dir.is_dir() {
            return Ok((Vec::new(), 0));
        }
        let mut jobs = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            let Ok(job) = serde_json::from_slice::<MediaGenerationJob>(&raw) else {
                continue;
            };
            if job.owner_user_id != owner_user_id {
                continue;
            }
            if modality.is_some_and(|m| job.modality != m) {
                continue;
            }
            if status.is_some_and(|s| job.status != s) {
                continue;
            }
            if let Some(cid) = conversation_id.filter(|s| !s.trim().is_empty()) {
                if job.conversation_id.as_deref() != Some(cid) {
                    continue;
                }
            }
            jobs.push(job);
        }
        jobs.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| b.generation_id.cmp(&a.generation_id))
        });
        let total = jobs.len();
        if limit > 0 && jobs.len() > limit {
            jobs.truncate(limit);
        }
        Ok((jobs, total))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_asset(
        &self,
        owner_user_id: i64,
        generation_id: &str,
        modality: MediaModality,
        bytes: &[u8],
        mime_hint: Option<&str>,
        duration_s: Option<f64>,
        now_ms: i64,
    ) -> io::Result<MediaAsset> {
        let asset_id = next_asset_id(now_ms);
        let (mime_type, ext) = sniff_media_mime_ext(bytes, modality, mime_hint);
        let filename = format!("{asset_id}{ext}");
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha256 = hex::encode(hasher.finalize());
        let dims = if modality == MediaModality::Image {
            sniff_image_dimensions(bytes)
        } else {
            None
        };
        let assets_dir = self.assets_dir(owner_user_id);
        let blob_path = assets_dir.join(&filename);
        atomic_write_bytes(&blob_path, bytes)?;

        let asset_url = format!("/api/v4/media/assets/{asset_id}");
        let preview_url = (modality == MediaModality::Image).then(|| asset_url.clone());
        let asset = MediaAsset {
            asset_id: asset_id.clone(),
            owner_user_id,
            generation_id: generation_id.to_owned(),
            modality,
            mime_type: mime_type.to_owned(),
            filename,
            size_bytes: bytes.len() as u64,
            sha256,
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            duration_s,
            asset_url,
            preview_url,
            created_at_ms: now_ms,
        };
        let meta_path = assets_dir.join(format!("{asset_id}.meta.json"));
        let meta_bytes = serde_json::to_vec_pretty(&asset)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_bytes(&meta_path, &meta_bytes)?;
        Ok(asset)
    }

    pub fn read_asset(
        &self,
        owner_user_id: i64,
        asset_id: &str,
    ) -> io::Result<Option<(MediaAsset, PathBuf)>> {
        if !is_safe_id(asset_id) {
            return Ok(None);
        }
        let assets_dir = self.assets_dir(owner_user_id);
        let meta_path = assets_dir.join(format!("{asset_id}.meta.json"));
        if !meta_path.is_file() {
            return Ok(None);
        }
        let raw = fs::read(&meta_path)?;
        let asset: MediaAsset = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if asset.owner_user_id != owner_user_id {
            return Ok(None);
        }
        let blob_path = assets_dir.join(&asset.filename);
        if !blob_path.is_file() {
            return Ok(None);
        }
        Ok(Some((asset, blob_path)))
    }

    /// Record a settled generation cost into the owner's unified append-only
    /// media spend ledger (`ledger.jsonl`).
    pub fn record_ledger_spend(&self, job: &MediaGenerationJob, cost_usd: f64) -> io::Result<()> {
        let kind = match job.modality {
            MediaModality::Image => MediaSpendKind::Image,
            MediaModality::Video => MediaSpendKind::Video,
            MediaModality::Music => MediaSpendKind::Audio,
            MediaModality::Speech => MediaSpendKind::Speech,
        };
        let entry = LedgerEntry {
            timestamp_ms: job.updated_at_ms.max(0) as u64,
            owner_id: format!("user:{}", job.owner_user_id),
            quote_hash: format!("media_gen:{}", job.generation_id),
            kind,
            creator_id: job.creator_id.clone(),
            model_id: job.model_id.clone(),
            units: job.assets.len().max(1) as f64,
            cost_usd: cost_usd.max(0.0),
            provider_request_id: job.provider_task_id.clone(),
        };
        let _ = record_spend_and_check_budget(&self.owner_dir(job.owner_user_id), &entry, None)?;
        Ok(())
    }

    /// Scan persisted non-terminal jobs on startup for crash recovery.
    /// Returns jobs that already have a `provider_task_id` (resumable pollers)
    /// and marks pre-submission orphaned jobs as failed cleanly.
    pub fn recover_inflight_jobs(&self, now_ms: i64) -> io::Result<Vec<MediaGenerationJob>> {
        if !self.root.is_dir() {
            return Ok(Vec::new());
        }
        let mut resumable = Vec::new();
        for owner_entry in fs::read_dir(&self.root)? {
            let owner_entry = owner_entry?;
            let jobs_dir = owner_entry.path().join("jobs");
            if !jobs_dir.is_dir() {
                continue;
            }
            for job_entry in fs::read_dir(&jobs_dir)? {
                let job_entry = job_entry?;
                let path = job_entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let Ok(raw) = fs::read(&path) else {
                    continue;
                };
                let Ok(mut job) = serde_json::from_slice::<MediaGenerationJob>(&raw) else {
                    continue;
                };
                if job.status.is_terminal() {
                    continue;
                }
                if job
                    .provider_task_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
                {
                    resumable.push(job);
                } else {
                    job.error = Some(
                        "Generation was interrupted before provider submission completed; retry to start a new job."
                            .to_owned(),
                    );
                    job.error_code = Some("interrupted_before_submit".to_owned());
                    let _ = transition_job(
                        &mut job,
                        MediaGenerationStatus::Failed,
                        None,
                        Some("Interrupted before submission".to_owned()),
                        now_ms,
                    );
                    let _ = self.commit_job(&job);
                }
            }
        }
        Ok(resumable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;
    use tofu_contracts::generated_media_generation::{
        MediaExecutionProtocol, MediaProviderAdapter, MediaQuotaStatus, SubscriptionSource,
        SubscriptionSourceKind,
    };

    fn sample_job(owner: i64, id: &str, modality: MediaModality) -> MediaGenerationJob {
        MediaGenerationJob {
            generation_id: id.into(),
            owner_user_id: owner,
            tenant_id: "default".into(),
            conversation_id: Some("conv-1".into()),
            modality,
            status: MediaGenerationStatus::Queued,
            progress_percent: Some(0),
            stage_message: Some("Queued".into()),
            prompt: "warm ceramic teacup in morning light".into(),
            model_id: "gpt-image-2".into(),
            creator_id: "openai".into(),
            wire_model_id: "gpt-image-2".into(),
            provider_id: "openai".into(),
            provider_name: "OpenAI".into(),
            provider_adapter: MediaProviderAdapter::Openai,
            execution_protocol: MediaExecutionProtocol::Sync,
            subscription_source: SubscriptionSource {
                source_kind: SubscriptionSourceKind::ApiKey,
                provider_id: "openai".into(),
                provider_name: "OpenAI".into(),
                subscription_id: None,
                credential_id: Some("cred-1".into()),
                account_id: None,
                account_alias: None,
                channel_tier: 2,
                quota_status: MediaQuotaStatus::Ok,
                quota_remaining_percent: None,
                overflow_available: false,
                unlocked_modalities: vec![MediaModality::Image],
            },
            params: Map::new(),
            input_refs: Vec::new(),
            provider_task_id: None,
            assets: Vec::new(),
            revised_prompt: None,
            response_text: None,
            pricing_estimate: None,
            actual_cost_usd: None,
            currency: Some("USD".into()),
            error: None,
            error_code: None,
            created_at_ms: 1000,
            updated_at_ms: 1000,
            started_at_ms: None,
            finished_at_ms: None,
        }
    }

    #[test]
    fn state_machine_enforces_lifecycle_and_terminal_fencing() {
        let mut job = sample_job(7, "mgen_1", MediaModality::Video);
        transition_job(
            &mut job,
            MediaGenerationStatus::Submitting,
            Some(10),
            None,
            1100,
        )
        .unwrap();
        assert_eq!(job.started_at_ms, Some(1100));
        transition_job(
            &mut job,
            MediaGenerationStatus::Rendering,
            Some(45),
            Some("Rendering frames".into()),
            1200,
        )
        .unwrap();
        transition_job(
            &mut job,
            MediaGenerationStatus::Rendering,
            Some(75),
            None,
            1300,
        )
        .unwrap();
        transition_job(
            &mut job,
            MediaGenerationStatus::Downloading,
            Some(90),
            None,
            1400,
        )
        .unwrap();
        transition_job(&mut job, MediaGenerationStatus::Ready, None, None, 1500).unwrap();
        assert_eq!(job.progress_percent, Some(100));
        assert_eq!(job.finished_at_ms, Some(1500));

        // Terminal fence rejects post-ready mutations.
        assert!(
            transition_job(&mut job, MediaGenerationStatus::Cancelled, None, None, 1600).is_err()
        );
        assert!(transition_job(&mut job, MediaGenerationStatus::Failed, None, None, 1600).is_err());
    }

    #[test]
    fn store_persists_jobs_assets_owner_isolation_and_recovery() {
        let tmp =
            std::env::temp_dir().join(format!("tofu_media_gen_store_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let store = GenerationStore::open(&tmp);

        let mut job1 = sample_job(42, "mgen_rec_1", MediaModality::Video);
        transition_job(
            &mut job1,
            MediaGenerationStatus::Submitting,
            Some(15),
            None,
            2000,
        )
        .unwrap();
        job1.provider_task_id = Some("upstream_task_99".into());
        transition_job(
            &mut job1,
            MediaGenerationStatus::Rendering,
            Some(40),
            None,
            2100,
        )
        .unwrap();
        store.save_job(&job1).unwrap();

        let job2 = sample_job(42, "mgen_orphan_2", MediaModality::Music);
        store.save_job(&job2).unwrap();

        // Owner isolation: owner 99 cannot see owner 42's job.
        assert!(store.get_job(99, "mgen_rec_1").unwrap().is_none());
        assert!(store.get_job(42, "mgen_rec_1").unwrap().is_some());

        // PNG magic + IHDR dimensions (16x8)
        let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fake_png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        fake_png.extend_from_slice(&16u32.to_be_bytes());
        fake_png.extend_from_slice(&8u32.to_be_bytes());
        let asset = store
            .save_asset(
                42,
                "mgen_rec_1",
                MediaModality::Image,
                &fake_png,
                None,
                None,
                2200,
            )
            .unwrap();
        assert_eq!(asset.mime_type, "image/png");
        assert_eq!(asset.width, Some(16));
        assert_eq!(asset.height, Some(8));
        assert!(store.read_asset(99, &asset.asset_id).unwrap().is_none());
        let (loaded, blob) = store.read_asset(42, &asset.asset_id).unwrap().unwrap();
        assert_eq!(loaded.sha256, asset.sha256);
        assert_eq!(fs::read(blob).unwrap(), fake_png);

        // Recovery returns the job with provider_task_id and fails the unsubmitted orphan.
        let resumable = store.recover_inflight_jobs(3000).unwrap();
        assert_eq!(resumable.len(), 1);
        assert_eq!(resumable[0].generation_id, "mgen_rec_1");
        let orphan = store.get_job(42, "mgen_orphan_2").unwrap().unwrap();
        assert_eq!(orphan.status, MediaGenerationStatus::Failed);
        assert_eq!(
            orphan.error_code.as_deref(),
            Some("interrupted_before_submit")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commit_job_fences_terminal_transition_to_single_winner() {
        let tmp = std::env::temp_dir().join(format!(
            "tofu_media_gen_fence_test_{}_{}",
            std::process::id(),
            next_generation_id(1)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let store = GenerationStore::open(&tmp);

        let mut job = sample_job(11, "mgen_fence_1", MediaModality::Video);
        transition_job(
            &mut job,
            MediaGenerationStatus::Submitting,
            Some(10),
            None,
            1000,
        )
        .unwrap();
        let non_term = store.commit_job(&job).unwrap();
        assert!(!non_term.transitioned_to_terminal);

        let first = store
            .update_job_if_non_terminal(11, "mgen_fence_1", |j| {
                let _ = transition_job(j, MediaGenerationStatus::Cancelled, Some(10), None, 1100);
            })
            .unwrap()
            .unwrap();
        assert!(first.transitioned_to_terminal);
        assert_eq!(first.job.status, MediaGenerationStatus::Cancelled);

        // Concurrent/late Ready commit cannot overwrite Cancelled or win settlement twice.
        let mut stale_ready = job.clone();
        transition_job(
            &mut stale_ready,
            MediaGenerationStatus::Ready,
            None,
            None,
            1200,
        )
        .unwrap();
        let second = store.commit_job(&stale_ready).unwrap();
        assert!(!second.transitioned_to_terminal);
        assert_eq!(second.job.status, MediaGenerationStatus::Cancelled);

        // Second cancel also reports transitioned_to_terminal = false.
        let third = store
            .update_job_if_non_terminal(11, "mgen_fence_1", |j| {
                let _ = transition_job(j, MediaGenerationStatus::Cancelled, Some(10), None, 1300);
            })
            .unwrap()
            .unwrap();
        assert!(!third.transitioned_to_terminal);
        assert_eq!(third.job.status, MediaGenerationStatus::Cancelled);

        let _ = fs::remove_dir_all(&tmp);
    }
}
