//! Durable owner-scoped multimodal generation state machine, crash-consistent
//! atomic job/asset persistence, media magic-byte sniffer, and spend ledger
//! recording (`contracts/media_generation_v1.schema.json`).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fs2::FileExt;
use sha2::{Digest, Sha256};
use tofu_contracts::generated_media_generation::{
    MediaAsset, MediaGenerationJob, MediaGenerationStatus, MediaModality,
};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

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

fn is_single_normal_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn parse_owner_dir_id(name: &str) -> Option<i64> {
    let suffix = name.strip_prefix("owner_")?;
    if suffix.is_empty()
        || !suffix.bytes().all(|b| b.is_ascii_digit())
        || (suffix.len() > 1 && suffix.starts_with('0'))
    {
        return None;
    }
    let parsed = suffix.parse::<u64>().ok()?;
    i64::try_from(parsed).ok()
}

fn json_entry_stem(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    (!stem.is_empty()).then_some(stem)
}

fn read_open_regular_bounded(
    file: fs::File,
    meta: &fs::Metadata,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let limit_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if meta.len() > limit_u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn map_open_errno(err: rustix::io::Errno) -> io::Error {
    use rustix::io::Errno;
    match err {
        Errno::LOOP => io::Error::new(io::ErrorKind::InvalidInput, "refusing to follow symlink"),
        Errno::ISDIR | Errno::NXIO => {
            io::Error::new(io::ErrorKind::InvalidData, "path is not a regular file")
        }
        other => io::Error::from(other),
    }
}

#[cfg(unix)]
fn map_dir_open_errno(err: rustix::io::Errno) -> io::Error {
    use rustix::io::Errno;
    match err {
        Errno::LOOP => io::Error::new(io::ErrorKind::InvalidInput, "refusing to follow symlink"),
        // On Linux, open/openat with O_DIRECTORY | O_NOFOLLOW returns ENOTDIR for symlinks too.
        Errno::NOTDIR => io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be a non-symlink directory",
        ),
        other => io::Error::from(other),
    }
}

#[cfg(unix)]
struct DirHandle(std::os::fd::OwnedFd);

#[cfg(not(unix))]
struct DirHandle(PathBuf);

#[cfg(unix)]
impl DirHandle {
    fn open(path: &Path) -> io::Result<Self> {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_dir_open_errno)?;
        Ok(Self(fd))
    }

    fn open_subdir(&self, name: &str) -> io::Result<Self> {
        use rustix::fs::{openat, Mode, OFlags};
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory name must be a single path segment",
            ));
        }
        let fd = openat(
            &self.0,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_dir_open_errno)?;
        Ok(Self(fd))
    }

    fn open_or_create_subdir(&self, name: &str) -> io::Result<Self> {
        use rustix::fs::{mkdirat, Mode};
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory name must be a single path segment",
            ));
        }
        match mkdirat(&self.0, name, Mode::from_raw_mode(0o777)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(err) => return Err(map_open_errno(err)),
        }
        self.open_subdir(name)
    }

    fn open_regular(&self, name: &str) -> io::Result<(fs::File, fs::Metadata)> {
        use rustix::fs::{openat, Mode, OFlags};
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name must be a single path segment",
            ));
        }
        let fd = openat(
            &self.0,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_open_errno)?;
        let file = fs::File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path is not a regular file",
            ));
        }
        Ok((file, meta))
    }

    fn open_lock_file(&self, name: &str) -> io::Result<fs::File> {
        use rustix::fs::{openat, Mode, OFlags};
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lock file name must be a single path segment",
            ));
        }
        let fd = openat(
            &self.0,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(map_open_errno)?;
        let file = fs::File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid media generation jobs lock file",
            ));
        }
        Ok(file)
    }

    fn list_utf8_names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::read_from(&self.0).map_err(io::Error::from)? {
            let entry = entry.map_err(io::Error::from)?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if name == "." || name == ".." {
                continue;
            }
            names.push(name.to_owned());
        }
        Ok(names)
    }

    fn atomic_write(&self, file_name: &str, bytes: &[u8]) -> io::Result<()> {
        use rustix::fs::{openat, renameat, unlinkat, AtFlags, Mode, OFlags};
        if !is_single_normal_filename(file_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name must be a single path segment",
            ));
        }
        let tmp_name = format!(
            "{file_name}.tmp.{}.{}",
            std::process::id(),
            ASSET_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let fd = openat(
            &self.0,
            &tmp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(map_open_errno)?;
        struct TempFileGuard<'a> {
            dir: &'a std::os::fd::OwnedFd,
            name: &'a str,
            armed: bool,
        }
        impl Drop for TempFileGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = unlinkat(self.dir, self.name, AtFlags::empty());
                }
            }
        }
        let mut guard = TempFileGuard {
            dir: &self.0,
            name: &tmp_name,
            armed: true,
        };
        {
            let mut file = fs::File::from(fd);
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
        }
        renameat(&self.0, &tmp_name, &self.0, file_name).map_err(map_open_errno)?;
        guard.armed = false;
        Ok(())
    }
}

#[cfg(not(unix))]
impl DirHandle {
    fn open(path: &Path) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        if !meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "path is not a directory",
            ));
        }
        Ok(Self(path.to_path_buf()))
    }

    fn open_subdir(&self, name: &str) -> io::Result<Self> {
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory name must be a single path segment",
            ));
        }
        Self::open(&self.0.join(name))
    }

    fn open_or_create_subdir(&self, name: &str) -> io::Result<Self> {
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory name must be a single path segment",
            ));
        }
        let path = self.0.join(name);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        Self::open(&path)
    }

    fn open_regular(&self, name: &str) -> io::Result<(fs::File, fs::Metadata)> {
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name must be a single path segment",
            ));
        }
        let candidate = self.0.join(name);
        let lmeta = fs::symlink_metadata(&candidate)?;
        if lmeta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        if !lmeta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path is not a regular file",
            ));
        }
        let canon_dir = fs::canonicalize(&self.0)?;
        let canon_file = fs::canonicalize(&candidate)?;
        if !canon_file.starts_with(&canon_dir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        let file = fs::File::open(&candidate)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path is not a regular file",
            ));
        }
        Ok((file, meta))
    }

    fn open_lock_file(&self, name: &str) -> io::Result<fs::File> {
        if !is_single_normal_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lock file name must be a single path segment",
            ));
        }
        let path = self.0.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow symlink",
                ));
            }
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
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid media generation jobs lock file",
            ));
        }
        Ok(file)
    }

    fn list_utf8_names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.0)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name == "." || name == ".." {
                continue;
            }
            names.push(name);
        }
        Ok(names)
    }

    fn atomic_write(&self, file_name: &str, bytes: &[u8]) -> io::Result<()> {
        if !is_single_normal_filename(file_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name must be a single path segment",
            ));
        }
        let tmp = self.0.join(format!(
            "{file_name}.tmp.{}.{}",
            std::process::id(),
            ASSET_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        struct TempFileGuard<'a> {
            path: &'a Path,
            armed: bool,
        }
        impl Drop for TempFileGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = fs::remove_file(self.path);
                }
            }
        }
        let mut guard = TempFileGuard {
            path: &tmp,
            armed: true,
        };
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, self.0.join(file_name))?;
        guard.armed = false;
        Ok(())
    }
}

impl DirHandle {
    fn open_or_create_root(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        Self::open(path)
    }

    fn open_if_exists(path: &Path) -> io::Result<Option<Self>> {
        match Self::open(path) {
            Ok(dir) => Ok(Some(dir)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn open_subdir_if_exists(&self, name: &str) -> io::Result<Option<Self>> {
        match self.open_subdir(name) {
            Ok(dir) => Ok(Some(dir)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn open_regular_if_exists(&self, name: &str) -> io::Result<Option<(fs::File, fs::Metadata)>> {
        match self.open_regular(name) {
            Ok(pair) => Ok(Some(pair)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn read_regular_bounded_if_exists(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some((file, meta)) = self.open_regular_if_exists(name)? else {
            return Ok(None);
        };
        read_open_regular_bounded(file, &meta, max_bytes).map(Some)
    }
}

fn atomic_write_bytes(dir: &DirHandle, file_name: &str, bytes: &[u8]) -> io::Result<()> {
    dir.atomic_write(file_name, bytes)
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

    #[cfg(test)]
    fn jobs_dir(&self, owner_user_id: i64) -> PathBuf {
        self.owner_dir(owner_user_id).join("jobs")
    }

    fn assets_dir(&self, owner_user_id: i64) -> PathBuf {
        self.owner_dir(owner_user_id).join("assets")
    }

    fn open_owner_subdir_nofollow_if_exists(
        &self,
        owner_user_id: i64,
        leaf: &str,
    ) -> io::Result<Option<DirHandle>> {
        let Some(root_dir) = DirHandle::open_if_exists(&self.root)? else {
            return Ok(None);
        };
        let owner_name = format!("owner_{owner_user_id}");
        let Some(owner_dir) = root_dir.open_subdir_if_exists(&owner_name)? else {
            return Ok(None);
        };
        owner_dir.open_subdir_if_exists(leaf)
    }

    fn ensure_owner_subdir_nofollow(
        &self,
        owner_user_id: i64,
        leaf: &str,
    ) -> io::Result<DirHandle> {
        let root_dir = DirHandle::open_or_create_root(&self.root)?;
        let owner_name = format!("owner_{owner_user_id}");
        let owner_dir = root_dir.open_or_create_subdir(&owner_name)?;
        owner_dir.open_or_create_subdir(leaf)
    }

    fn lock_owner_jobs(&self, owner_user_id: i64) -> io::Result<fs::File> {
        let dir = self.ensure_owner_subdir_nofollow(owner_user_id, "jobs")?;
        let file = dir.open_lock_file(".jobs.lock")?;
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
        let dir = self.ensure_owner_subdir_nofollow(job.owner_user_id, "jobs")?;
        let file_name = format!("{}.json", job.generation_id);
        let bytes = serde_json::to_vec_pretty(job)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_bytes(&dir, &file_name, &bytes)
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
        let Some(jobs_dir) = self.open_owner_subdir_nofollow_if_exists(owner_user_id, "jobs")?
        else {
            return Ok(None);
        };
        let file_name = format!("{generation_id}.json");
        let Some(raw) = jobs_dir.read_regular_bounded_if_exists(&file_name, MAX_PAYLOAD_BYTES)?
        else {
            return Ok(None);
        };
        let job: MediaGenerationJob = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if job.owner_user_id != owner_user_id {
            return Ok(None);
        }
        if job.generation_id != generation_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "media generation job generation_id mismatch",
            ));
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
        let Some(jobs_dir) = self.open_owner_subdir_nofollow_if_exists(owner_user_id, "jobs")?
        else {
            return Ok((Vec::new(), 0));
        };
        let mut jobs = Vec::new();
        for name in jobs_dir.list_utf8_names()? {
            let Some(stem) = json_entry_stem(&name) else {
                continue;
            };
            let Ok(Some(raw)) = jobs_dir.read_regular_bounded_if_exists(&name, MAX_PAYLOAD_BYTES)
            else {
                continue;
            };
            let Ok(job) = serde_json::from_slice::<MediaGenerationJob>(&raw) else {
                continue;
            };
            if job.owner_user_id != owner_user_id || job.generation_id != stem {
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
        let assets_dir = self.ensure_owner_subdir_nofollow(owner_user_id, "assets")?;
        atomic_write_bytes(&assets_dir, &filename, bytes)?;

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
        let meta_name = format!("{asset_id}.meta.json");
        let meta_bytes = serde_json::to_vec_pretty(&asset)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_bytes(&assets_dir, &meta_name, &meta_bytes)?;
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
        let Some(assets_handle) =
            self.open_owner_subdir_nofollow_if_exists(owner_user_id, "assets")?
        else {
            return Ok(None);
        };
        let meta_name = format!("{asset_id}.meta.json");
        let Some(raw) =
            assets_handle.read_regular_bounded_if_exists(&meta_name, MAX_PAYLOAD_BYTES)?
        else {
            return Ok(None);
        };
        let asset: MediaAsset = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if asset.owner_user_id != owner_user_id {
            return Ok(None);
        }
        if asset.asset_id != asset_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "media asset metadata asset_id mismatch",
            ));
        }
        if !is_single_normal_filename(&asset.filename) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid media asset filename",
            ));
        }
        if assets_handle
            .open_regular_if_exists(&asset.filename)?
            .is_none()
        {
            return Ok(None);
        }
        let blob_path = self.assets_dir(owner_user_id).join(&asset.filename);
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
        let Some(root_dir) = DirHandle::open_if_exists(&self.root)? else {
            return Ok(Vec::new());
        };
        let mut resumable = Vec::new();
        for owner_name in root_dir.list_utf8_names()? {
            let Some(owner_id) = parse_owner_dir_id(&owner_name) else {
                continue;
            };
            let Ok(Some(owner_dir)) = root_dir.open_subdir_if_exists(&owner_name) else {
                continue;
            };
            let Ok(Some(jobs_dir)) = owner_dir.open_subdir_if_exists("jobs") else {
                continue;
            };
            for job_name in jobs_dir.list_utf8_names()? {
                let Some(stem) = json_entry_stem(&job_name) else {
                    continue;
                };
                let Ok(Some(raw)) =
                    jobs_dir.read_regular_bounded_if_exists(&job_name, MAX_PAYLOAD_BYTES)
                else {
                    continue;
                };
                let Ok(mut job) = serde_json::from_slice::<MediaGenerationJob>(&raw) else {
                    continue;
                };
                if job.owner_user_id != owner_id || job.generation_id != stem {
                    continue;
                }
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

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "tofu_media_gen_{label}_{}_{}",
                std::process::id(),
                next_generation_id(1)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn save_sample_png(store: &GenerationStore, owner: i64, gen_id: &str) -> MediaAsset {
        let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fake_png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        fake_png.extend_from_slice(&4u32.to_be_bytes());
        fake_png.extend_from_slice(&4u32.to_be_bytes());
        store
            .save_asset(
                owner,
                gen_id,
                MediaModality::Image,
                &fake_png,
                Some("image/png"),
                None,
                5000,
            )
            .unwrap()
    }

    #[cfg(unix)]
    fn create_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn read_asset_rejects_symlinked_meta_blob_and_dir() {
        use std::os::unix::fs::symlink;

        let tmp = TestDir::new("asset_symlink");
        let outside = TestDir::new("asset_symlink_outside");
        let store = GenerationStore::open(tmp.path());
        let asset = save_sample_png(&store, 7, "mgen_sym_1");
        let assets_dir = store.assets_dir(7);
        let meta_path = assets_dir.join(format!("{}.meta.json", asset.asset_id));
        let blob_path = assets_dir.join(&asset.filename);

        let outside_blob = outside.path().join("secret.png");
        fs::write(&outside_blob, b"secret-blob").unwrap();
        let outside_meta = outside.path().join("secret.meta.json");
        fs::copy(&meta_path, &outside_meta).unwrap();

        // Symlinked blob.
        fs::remove_file(&blob_path).unwrap();
        symlink(&outside_blob, &blob_path).unwrap();
        let err = store
            .read_asset(7, &asset.asset_id)
            .expect_err("symlinked blob must be rejected");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected blob symlink err: {err}"
        );

        // Restore real blob, replace .meta.json with symlink.
        fs::remove_file(&blob_path).unwrap();
        fs::write(&blob_path, b"real").unwrap();
        fs::remove_file(&meta_path).unwrap();
        symlink(&outside_meta, &meta_path).unwrap();
        let err = store
            .read_asset(7, &asset.asset_id)
            .expect_err("symlinked .meta.json must be rejected");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected meta symlink err: {err}"
        );

        // Symlinked assets directory.
        let outside_assets = outside.path().join("assets");
        fs::create_dir_all(&outside_assets).unwrap();
        fs::copy(
            &outside_meta,
            outside_assets.join(format!("{}.meta.json", asset.asset_id)),
        )
        .unwrap();
        fs::write(outside_assets.join(&asset.filename), b"real").unwrap();
        fs::remove_dir_all(&assets_dir).unwrap();
        symlink(&outside_assets, &assets_dir).unwrap();
        let err = store
            .read_asset(7, &asset.asset_id)
            .expect_err("symlinked assets_dir must be rejected");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected assets_dir symlink err: {err}"
        );

        // Symlinked owner directory.
        let outside_owner = outside.path().join("owner_7");
        fs::create_dir_all(outside_owner.join("assets")).unwrap();
        fs::copy(
            &outside_meta,
            outside_owner
                .join("assets")
                .join(format!("{}.meta.json", asset.asset_id)),
        )
        .unwrap();
        fs::write(outside_owner.join("assets").join(&asset.filename), b"real").unwrap();
        let owner_dir = store.owner_dir(7);
        fs::remove_dir_all(&owner_dir).unwrap();
        symlink(&outside_owner, &owner_dir).unwrap();
        let err = store
            .read_asset(7, &asset.asset_id)
            .expect_err("symlinked owner_dir must be rejected");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected owner_dir symlink err: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_asset_rejects_fifo_without_blocking() {
        let tmp = TestDir::new("asset_fifo");
        let store = GenerationStore::open(tmp.path());
        let asset = save_sample_png(&store, 7, "mgen_fifo_1");
        let assets_dir = store.assets_dir(7);
        let meta_path = assets_dir.join(format!("{}.meta.json", asset.asset_id));
        let blob_path = assets_dir.join(&asset.filename);

        // FIFO at blob.
        fs::remove_file(&blob_path).unwrap();
        create_fifo(&blob_path);
        let err = store
            .read_asset(7, &asset.asset_id)
            .expect_err("FIFO blob must be rejected");
        assert!(
            err.to_string().contains("regular"),
            "unexpected blob FIFO err: {err}"
        );

        // FIFO at .meta.json.
        fs::remove_file(&meta_path).unwrap();
        create_fifo(&meta_path);
        let err = store
            .read_asset(7, &asset.asset_id)
            .expect_err("FIFO .meta.json must be rejected");
        assert!(
            err.to_string().contains("regular"),
            "unexpected meta FIFO err: {err}"
        );
    }

    #[test]
    fn read_asset_rejects_filename_traversal_and_identity_mismatch() {
        let tmp = TestDir::new("asset_traversal");
        let store = GenerationStore::open(tmp.path());
        let asset = save_sample_png(&store, 7, "mgen_trav_1");
        let owner_dir = store.owner_dir(7);
        let assets_dir = store.assets_dir(7);
        let meta_path = assets_dir.join(format!("{}.meta.json", asset.asset_id));

        fs::write(owner_dir.join("escape.png"), b"escape").unwrap();
        let sub = assets_dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("file.png"), b"nested").unwrap();
        let abs_target = tmp.path().join("abs.png");
        fs::write(&abs_target, b"abs").unwrap();

        let bad_names = [
            "../escape.png",
            "/etc/passwd",
            abs_target.to_str().unwrap(),
            "sub/file.png",
            "sub\\file.png",
            ".",
            "..",
            "",
            "bad\0.png",
            "./escape.png",
            "sub/",
        ];
        for bad in bad_names {
            let mut tampered = asset.clone();
            tampered.filename = bad.to_owned();
            fs::write(&meta_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
            let res = store.read_asset(7, &asset.asset_id);
            assert!(
                res.is_err(),
                "expected Err for traversed filename {bad:?}, got {res:?}"
            );
        }

        // Mismatched asset_id.
        let mut wrong_id = asset.clone();
        wrong_id.asset_id = "masset_other".to_owned();
        fs::write(&meta_path, serde_json::to_vec(&wrong_id).unwrap()).unwrap();
        assert!(
            store.read_asset(7, &asset.asset_id).is_err(),
            "mismatched asset_id must be rejected"
        );

        // Mismatched owner_user_id.
        let mut wrong_owner = asset.clone();
        wrong_owner.owner_user_id = 999;
        fs::write(&meta_path, serde_json::to_vec(&wrong_owner).unwrap()).unwrap();
        assert!(
            store.read_asset(7, &asset.asset_id).unwrap().is_none(),
            "mismatched owner_user_id must be rejected"
        );
    }

    #[test]
    fn read_asset_rejects_oversized_sparse_metadata() {
        let tmp = TestDir::new("asset_oversize");
        let store = GenerationStore::open(tmp.path());
        let assets_dir = store.assets_dir(7);
        fs::create_dir_all(&assets_dir).unwrap();
        let meta_path = assets_dir.join("masset_huge.meta.json");
        let file = fs::File::create(&meta_path).unwrap();
        file.set_len((tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64) + 1)
            .unwrap();
        drop(file);

        let err = store
            .read_asset(7, "masset_huge")
            .expect_err("oversized sparse .meta.json must be rejected");
        assert!(
            err.to_string().contains("exceeds"),
            "unexpected oversize meta err: {err}"
        );

        // Exact boundary passes, boundary + 1 fails.
        let handle = DirHandle::open(&assets_dir).unwrap();
        fs::write(assets_dir.join("exact.txt"), b"1234").unwrap();
        assert_eq!(
            handle
                .read_regular_bounded_if_exists("exact.txt", 4)
                .unwrap()
                .as_deref(),
            Some(b"1234".as_slice())
        );
        let err = handle
            .read_regular_bounded_if_exists("exact.txt", 3)
            .expect_err("file over bound must fail");
        assert!(err.to_string().contains("exceeds"));
    }

    #[cfg(unix)]
    #[test]
    fn lock_owner_jobs_rejects_symlink_and_fifo_and_atomic_write_cleans_temp() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = TestDir::new("lock_nofollow");
        let outside = TestDir::new("lock_outside");
        let store = GenerationStore::open(tmp.path());
        let jobs_dir = store.jobs_dir(7);
        fs::create_dir_all(&jobs_dir).unwrap();
        let lock_path = jobs_dir.join(".jobs.lock");
        let dangling_target = outside.path().join("must_not_exist");
        symlink(&dangling_target, &lock_path).unwrap();

        let err = store
            .lock_owner_jobs(7)
            .expect_err("symlinked .jobs.lock must be rejected");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected lock symlink err: {err}"
        );
        assert!(
            !dangling_target.exists(),
            "dangling symlink target must not be created"
        );

        // FIFO at .jobs.lock must be rejected without blocking.
        fs::remove_file(&lock_path).unwrap();
        create_fifo(&lock_path);
        assert!(
            store.lock_owner_jobs(7).is_err(),
            "FIFO .jobs.lock must be rejected"
        );

        // Regular lock file is created with mode 0o600.
        fs::remove_file(&lock_path).unwrap();
        let guard = store.lock_owner_jobs(7).unwrap();
        let mode = guard.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "lock file mode must be 0o600");
        drop(guard);

        // Symlinked owner dir must also be rejected on writes and locks without touching target.
        let outside_owner = outside.path().join("owner_9");
        fs::create_dir_all(&outside_owner).unwrap();
        symlink(&outside_owner, store.owner_dir(9)).unwrap();
        let owner9_job = sample_job(9, "mgen_escape", MediaModality::Image);
        assert!(store.save_job(&owner9_job).is_err());
        assert!(store.lock_owner_jobs(9).is_err());
        assert!(!outside_owner.join("jobs").exists());

        // Atomic write creates 0o600 file and cleans temp file when rename fails (target is a dir).
        let jobs_handle = DirHandle::open(&jobs_dir).unwrap();
        let target_file = jobs_dir.join("mgen_mode.json");
        atomic_write_bytes(&jobs_handle, "mgen_mode.json", b"{}").unwrap();
        let file_mode = fs::metadata(&target_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "atomic write file mode must be 0o600");

        let dir_target = jobs_dir.join("mgen_is_dir.json");
        fs::create_dir(&dir_target).unwrap();
        assert!(atomic_write_bytes(&jobs_handle, "mgen_is_dir.json", b"{}").is_err());
        for entry in fs::read_dir(&jobs_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".tmp."),
                "leaked temp file after failed rename: {name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn get_job_list_jobs_and_recover_reject_symlinks_oversize_and_owner_mismatch() {
        use std::os::unix::fs::symlink;

        let tmp = TestDir::new("jobs_nofollow");
        let outside = TestDir::new("jobs_outside");
        let store = GenerationStore::open(tmp.path());

        let mut real_job = sample_job(42, "mgen_real", MediaModality::Image);
        real_job.provider_task_id = Some("task_42".into());
        store.save_job(&real_job).unwrap();

        let jobs_dir = store.jobs_dir(42);
        let outside_job_path = outside.path().join("mgen_ext.json");
        let mut ext_job = sample_job(42, "mgen_ext", MediaModality::Image);
        ext_job.provider_task_id = Some("task_ext".into());
        fs::write(&outside_job_path, serde_json::to_vec(&ext_job).unwrap()).unwrap();

        // Symlinked job file.
        symlink(&outside_job_path, jobs_dir.join("mgen_ext.json")).unwrap();
        let err = store
            .get_job(42, "mgen_ext")
            .expect_err("symlinked job file must be rejected by get_job");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected get_job symlink err: {err}"
        );

        // Oversized sparse job file.
        let huge_path = jobs_dir.join("mgen_huge.json");
        fs::File::create(&huge_path)
            .unwrap()
            .set_len((tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64) + 1)
            .unwrap();
        let err = store
            .get_job(42, "mgen_huge")
            .expect_err("oversized job file must be rejected by get_job");
        assert!(
            err.to_string().contains("exceeds"),
            "unexpected get_job oversize err: {err}"
        );

        // Mismatched owner_user_id inside owner_42/jobs (e.g. forged owner 77) and owner_bad dir.
        let mut forged = sample_job(77, "mgen_forged", MediaModality::Image);
        forged.provider_task_id = Some("task_forged".into());
        fs::write(
            jobs_dir.join("mgen_forged.json"),
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();

        // Symlinked owner dir.
        let outside_owner = outside.path().join("owner_88");
        fs::create_dir_all(outside_owner.join("jobs")).unwrap();
        let mut sym_owner_job = sample_job(88, "mgen_sym_owner", MediaModality::Image);
        sym_owner_job.provider_task_id = Some("task_88".into());
        fs::write(
            outside_owner.join("jobs/mgen_sym_owner.json"),
            serde_json::to_vec(&sym_owner_job).unwrap(),
        )
        .unwrap();
        symlink(&outside_owner, store.owner_dir(88)).unwrap();

        // Non-numeric owner dir name.
        let bad_owner = store.root.join("owner_abc/jobs");
        fs::create_dir_all(&bad_owner).unwrap();
        fs::write(
            bad_owner.join("mgen_forged.json"),
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();

        // Leading-zero owner dir name must not alias owner_42.
        let zero_owner = store.root.join("owner_042/jobs");
        fs::create_dir_all(&zero_owner).unwrap();
        let mut zero_job = sample_job(42, "mgen_zero", MediaModality::Image);
        zero_job.provider_task_id = Some("task_zero".into());
        fs::write(
            zero_owner.join("mgen_zero.json"),
            serde_json::to_vec(&zero_job).unwrap(),
        )
        .unwrap();

        // FIFO job entry must be rejected by get_job and skipped by list_jobs/recover without blocking.
        create_fifo(&jobs_dir.join("mgen_fifo.json"));
        assert!(store.get_job(42, "mgen_fifo").is_err());

        // Renamed/mismatched generation_id must be rejected by get_job and ignored by list/recover.
        let mut wrong_stem = sample_job(42, "mgen_other_id", MediaModality::Image);
        wrong_stem.provider_task_id = Some("task_wrong_stem".into());
        fs::write(
            jobs_dir.join("mgen_spoof.json"),
            serde_json::to_vec(&wrong_stem).unwrap(),
        )
        .unwrap();
        assert!(store.get_job(42, "mgen_spoof").is_err());

        // Symlinked jobs subdir inside a valid owner dir must be skipped by recover and rejected by list/get.
        let owner55 = store.owner_dir(55);
        fs::create_dir_all(&owner55).unwrap();
        symlink(outside_owner.join("jobs"), owner55.join("jobs")).unwrap();
        assert!(store.get_job(55, "mgen_sym_owner").is_err());
        assert!(store.list_jobs(55, None, None, None, 0).is_err());

        let (listed, total) = store.list_jobs(42, None, None, None, 0).unwrap();
        assert_eq!(total, 1);
        assert_eq!(listed[0].generation_id, "mgen_real");

        let resumable = store.recover_inflight_jobs(9000).unwrap();
        assert_eq!(resumable.len(), 1, "resumable: {resumable:?}");
        assert_eq!(resumable[0].generation_id, "mgen_real");
    }
}
