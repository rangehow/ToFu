//! Confined workspace filesystem tools (`read_file`, `write_file`, `edit_file`)
//! with per-path sorted reentrant mutexes (NO workspace lease) and atomic
//! sole-fd-ownership temp-file replacement.
//!
//! Standing invariants preserved (`docs/RUST_REWRITE_EVIDENCE.md`):
//! - "Tool calls take no workspace lease; per-path mutex for one
//!   read-modify-write, sorted, reentrant; calls in a round run in parallel"
//!   (`packages/tofu-project/src`).
//! - "Atomic writers own the temp descriptor and close it in every path;
//!   ENOENT during a racing replace on FUSE is not absence".

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, UNIX_EPOCH};

use crate::engine::types::ToolRun;
use serde_json::Value;
use sha2::{Digest, Sha256};
pub use tofu_resource_fabric::workspace_mutation::looks_binary;
use tofu_resource_fabric::{
    workspace::WORKSPACE_URI_PREFIX,
    workspace_file::FilePrefix,
    workspace_mutation::{FileMutation, TextEdit, WorkspaceMutationRequest},
};

/// Default line/byte read ceilings matching the bounded `read_file` surface.
pub const DEFAULT_READ_MAX_LINES: usize = 800;
pub const DEFAULT_READ_MAX_BYTES: usize = 64 * 1024;
pub use tofu_resource_fabric::workspace_file::HARD_READ_MAX_BYTES;

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

// ── Per-path sorted reentrant mutex (no workspace lease) ─────────────────────

struct ReentrantState {
    owner: Option<ThreadId>,
    depth: usize,
}

struct ReentrantLock {
    state: Mutex<ReentrantState>,
    cv: Condvar,
}

impl ReentrantLock {
    fn new() -> Self {
        Self {
            state: Mutex::new(ReentrantState {
                owner: None,
                depth: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) {
        let me = thread::current().id();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match guard.owner {
                None => {
                    guard.owner = Some(me);
                    guard.depth = 1;
                    return;
                }
                Some(owner) if owner == me => {
                    guard.depth += 1;
                    return;
                }
                Some(_) => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    fn unlock(&self) {
        let me = thread::current().id();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert_eq!(guard.owner, Some(me));
        if guard.owner == Some(me) {
            guard.depth = guard.depth.saturating_sub(1);
            if guard.depth == 0 {
                guard.owner = None;
                self.cv.notify_one();
            }
        }
    }
}

struct MutexEntry {
    lock: Arc<ReentrantLock>,
    waiters_and_holders: usize,
}

/// Process-local per-path sorted reentrant mutex (`packages/tofu-project/src`).
///
/// Entries live only while held or awaited, so idle workspaces consume zero
/// resident memory. Acquiring multiple paths always sorts and deduplicates them
/// to guarantee deadlock freedom. Never acquires a workspace lease.
#[derive(Default)]
pub struct FileEditMutex {
    table: Mutex<HashMap<PathBuf, MutexEntry>>,
}

impl FileEditMutex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Global shared per-path mutex so concurrent Turns in one resident host
    /// serialize edits to the same canonical path without blocking disjoint paths.
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<FileEditMutex>> = OnceLock::new();
        GLOBAL.get_or_init(|| Arc::new(FileEditMutex::new()))
    }

    /// Hold every distinct resolved path's mutex in sorted order; release in reverse.
    pub fn lock_paths<'a>(&'a self, paths: &[PathBuf]) -> FileEditGuard<'a> {
        let ordered: BTreeSet<PathBuf> = paths.iter().cloned().collect();
        let mut held: Vec<(PathBuf, Arc<ReentrantLock>)> = Vec::with_capacity(ordered.len());
        for path in ordered {
            let lock = {
                let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
                let entry = table.entry(path.clone()).or_insert_with(|| MutexEntry {
                    lock: Arc::new(ReentrantLock::new()),
                    waiters_and_holders: 0,
                });
                entry.waiters_and_holders += 1;
                Arc::clone(&entry.lock)
            };
            lock.lock();
            held.push((path, lock));
        }
        FileEditGuard { table: self, held }
    }

    /// Current live entries in the mutex table (for verifying zero idle retention).
    pub fn active_entry_count(&self) -> usize {
        self.table.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn leave(&self, path: &Path, lock: &Arc<ReentrantLock>) {
        let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let remove = if let Some(entry) = table.get_mut(path) {
            if Arc::ptr_eq(&entry.lock, lock) {
                entry.waiters_and_holders = entry.waiters_and_holders.saturating_sub(1);
                entry.waiters_and_holders == 0
            } else {
                false
            }
        } else {
            false
        };
        if remove {
            table.remove(path);
        }
    }
}

/// RAII guard holding per-path mutexes in reverse-release order.
pub struct FileEditGuard<'a> {
    table: &'a FileEditMutex,
    held: Vec<(PathBuf, Arc<ReentrantLock>)>,
}

impl Drop for FileEditGuard<'_> {
    fn drop(&mut self) {
        while let Some((path, lock)) = self.held.pop() {
            lock.unlock();
            self.table.leave(&path, &lock);
        }
    }
}

// ── Workspace path confinement ───────────────────────────────────────────────

/// Lexically normalize a relative path without touching the filesystem,
/// refusing any traversal above the workspace root.
fn normalize_relative(rel: &Path) -> Result<PathBuf, String> {
    let mut normalized = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(format!(
                        "path {:?} escapes workspace root",
                        rel.to_string_lossy()
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "unexpected root component in relative path {:?}",
                    rel.to_string_lossy()
                ));
            }
        }
    }
    Ok(normalized)
}

/// Resolve `raw_path` strictly inside `workspace_root`, refusing `..` escapes,
/// absolute escapes, NUL bytes, and symlinks pointing outside the workspace
/// (including dangling symlinks).
pub fn resolve_confined_path(workspace_root: &Path, raw_path: &str) -> Result<PathBuf, String> {
    if raw_path.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    if raw_path.bytes().any(|b| b == 0) {
        return Err("path must not contain NUL bytes".to_owned());
    }
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("workspace root unavailable: {err}"))?;

    let raw = Path::new(raw_path);
    let candidate = if raw.is_absolute() {
        // An absolute path is accepted only if it resolves lexically and
        // canonically inside `canonical_root`.
        let mut normalized = PathBuf::new();
        for comp in raw.components() {
            match comp {
                Component::RootDir => normalized.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::Normal(p) => normalized.push(p),
                Component::ParentDir => {
                    normalized.pop();
                }
                Component::Prefix(p) => normalized.push(p.as_os_str()),
            }
        }
        if !normalized.starts_with(&canonical_root) {
            // Also compare against non-canonical workspace_root in case workspace_root itself is behind a symlink.
            if let Ok(stripped) = normalized.strip_prefix(workspace_root) {
                canonical_root.join(stripped)
            } else {
                return Err(format!("path {raw_path:?} escapes workspace root"));
            }
        } else {
            normalized
        }
    } else {
        let rel = normalize_relative(raw)?;
        canonical_root.join(rel)
    };

    // Walk ancestors up to the deepest existing node and verify its canonical
    // path stays strictly inside `canonical_root`.
    let mut existing = candidate.as_path();
    let mut suffix_parts: Vec<&std::ffi::OsStr> = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix_parts.push(name);
        match existing.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => existing = parent,
            _ => break,
        }
    }

    // If `existing` is a symlink (including a dangling symlink), verify its target!
    if let Ok(meta) = fs::symlink_metadata(existing) {
        if meta.file_type().is_symlink() {
            match fs::canonicalize(existing) {
                Ok(canon) => {
                    if !canon.starts_with(&canonical_root) {
                        return Err(format!("path {raw_path:?} escapes workspace via symlink"));
                    }
                    let mut rebuilt = canon;
                    for part in suffix_parts.into_iter().rev() {
                        rebuilt.push(part);
                    }
                    return Ok(rebuilt);
                }
                Err(_) => {
                    // Dangling symlink: inspect link target and refuse if outside root.
                    let target = fs::read_link(existing)
                        .map_err(|err| format!("unreadable symlink {raw_path:?}: {err}"))?;
                    let resolved_target = if target.is_absolute() {
                        target
                    } else {
                        existing.parent().unwrap_or(&canonical_root).join(target)
                    };
                    let mut norm_target = PathBuf::new();
                    for comp in resolved_target.components() {
                        match comp {
                            Component::RootDir => norm_target.push(comp.as_os_str()),
                            Component::CurDir => {}
                            Component::Normal(p) => norm_target.push(p),
                            Component::ParentDir => {
                                norm_target.pop();
                            }
                            Component::Prefix(p) => norm_target.push(p.as_os_str()),
                        }
                    }
                    if !norm_target.starts_with(&canonical_root) {
                        return Err(format!(
                            "path {raw_path:?} escapes workspace via dangling symlink"
                        ));
                    }
                    return Ok(candidate);
                }
            }
        }
    }

    let canon_existing = fs::canonicalize(existing)
        .map_err(|err| format!("cannot resolve path {raw_path:?}: {err}"))?;
    if !canon_existing.starts_with(&canonical_root) {
        return Err(format!("path {raw_path:?} escapes workspace via symlink"));
    }
    let mut final_path = canon_existing;
    for part in suffix_parts.into_iter().rev() {
        final_path.push(part);
    }
    Ok(final_path)
}

/// Format `path` relative to canonical `workspace_root`.
pub fn workspace_relative_display(workspace_root: &Path, path: &Path) -> String {
    let canon_root =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    path.strip_prefix(&canon_root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

// ── Atomic temp-file writer with sole fd ownership ───────────────────────────

/// Atomically replace `target` using a same-directory temp file with sole file
/// descriptor ownership:
/// - Exclusive creation (`create_new` + `O_NOFOLLOW` on Unix)
/// - Full write + `sync_all()` + explicit descriptor close BEFORE `rename`
/// - Unlink temp file on EVERY error path
/// - Best-effort parent directory `sync_all()` after rename
pub fn atomic_write_file(target: &Path, data: &[u8]) -> io::Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    #[cfg(unix)]
    let existing_mode: Option<u32> = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(target)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    };

    let base_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();

    let (mut file, tmp_path) = loop {
        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.{pid}.{nonce}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(existing_mode.unwrap_or(0o644))
                .custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&candidate) {
            Ok(f) => break (f, candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    // Write, preserve permissions, sync, and explicitly close sole fd before rename.
    let write_outcome: io::Result<()> = (|| {
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            // SAFETY: setting file mode bits on our exclusively owned temp fd.
            let rc = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();

    // Sole descriptor closes unconditionally here, before rename or cleanup.
    drop(file);

    if let Err(err) = write_outcome {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Best-effort directory sync so rename durability is flushed when supported.
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

// ── Binary detection & bounded read ──────────────────────────────────────────

/// Read a file with `O_NOFOLLOW` (closing symlink TOCTOU escapes after
/// [`resolve_confined_path`]) and one brief retry on FUSE rename-window `ENOENT`.
fn read_bounded_bytes(path: &Path, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut attempt = 0;
    let file = loop {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        match opts.open(path) {
            Ok(f) => break f,
            Err(err) if err.kind() == io::ErrorKind::NotFound && attempt == 0 => {
                attempt += 1;
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err),
        }
    };
    let mut buf = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    Ok((buf, truncated))
}

// ── Exact fresh-unchanged read_file deduplication ────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReadRangeKey {
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub max_lines: Option<usize>,
    pub max_bytes: usize,
}

impl ReadRangeKey {
    pub fn from_args(args: &Value) -> Self {
        let max_bytes = usize_arg(args, &["max_bytes", "maxBytes"])
            .unwrap_or(DEFAULT_READ_MAX_BYTES)
            .clamp(1, HARD_READ_MAX_BYTES);
        let start_line = usize_arg(args, &["start_line", "StartLine", "offset"]);
        let end_line = usize_arg(args, &["end_line", "EndLine"]);
        let max_lines = usize_arg(args, &["limit", "max_lines", "maxLines"]);
        Self {
            start_line,
            end_line,
            max_lines,
            max_bytes,
        }
    }

    pub fn is_full_file(&self) -> bool {
        self.start_line.is_none() && self.end_line.is_none() && self.max_lines.is_none()
    }

    pub fn format_label(&self) -> String {
        match (self.start_line, self.end_line, self.max_lines) {
            (None, None, None) => "full".to_owned(),
            (Some(s), Some(e), _) => format!("L{s}-L{e}"),
            (Some(s), None, Some(l)) => format!("L{s}+{l}"),
            (Some(s), None, None) => format!("L{s}-"),
            (None, Some(e), _) => format!("L1-L{e}"),
            (None, None, Some(l)) => format!("L1+{l}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SeenReadEntry {
    pub content_sha256: [u8; 32],
    pub mtime_ns: Option<i128>,
    pub size: u64,
    pub call_id: String,
    pub compaction_epoch: u64,
    /// True iff this entry delivered the entire untruncated file content in the
    /// active context epoch, so any unchanged ranged read is strictly enclosed.
    pub enclosing_full_file: bool,
}

/// Per-Turn exact tracker of seen workspace paths (for `enforce_read_before_edit`)
/// and active-epoch file reads (for zero-hyperparameter fresh-unchanged dedup).
#[derive(Default)]
pub struct ReadFileTracker {
    seen_paths: HashSet<PathBuf>,
    seen_reads: HashMap<(PathBuf, ReadRangeKey), SeenReadEntry>,
}

impl ReadFileTracker {
    pub fn contains_path(&self, path: &Path) -> bool {
        self.seen_paths.contains(path)
    }

    pub fn mark_seen_and_invalidate(&mut self, path: PathBuf) {
        self.invalidate_path(&path);
        self.seen_paths.insert(path);
    }

    pub fn invalidate_path(&mut self, path: &Path) {
        self.seen_reads.retain(|(p, _), _| p != path);
    }

    pub fn lookup_fresh(
        &self,
        path: &Path,
        range: &ReadRangeKey,
        mtime_ns: Option<i128>,
        size: u64,
        content_sha256: &[u8; 32],
        compaction_epoch: u64,
    ) -> Option<&SeenReadEntry> {
        let mtime = mtime_ns?;
        let matches = |entry: &SeenReadEntry| {
            entry.compaction_epoch == compaction_epoch
                && entry.size == size
                && entry.mtime_ns == Some(mtime)
                && entry.content_sha256 == *content_sha256
        };
        if let Some(entry) = self.seen_reads.get(&(path.to_path_buf(), range.clone())) {
            if matches(entry) {
                return Some(entry);
            }
        }
        self.seen_reads
            .iter()
            .find(|((p, _), entry)| p == path && entry.enclosing_full_file && matches(entry))
            .map(|(_, entry)| entry)
    }

    pub fn record_read(&mut self, path: PathBuf, range: ReadRangeKey, entry: SeenReadEntry) {
        self.seen_paths.insert(path.clone());
        self.seen_reads.insert((path, range), entry);
    }
}

fn metadata_mtime_ns(metadata: &fs::Metadata) -> Option<i128> {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
}

fn short_sha256_hex(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(12);
    for b in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(super) struct ReadDedupContext<'a> {
    pub tracker: &'a Mutex<ReadFileTracker>,
    pub call_id: &'a str,
    pub compaction_epoch: u64,
}

// ── Tool handlers: read_file, write_file, edit_file ──────────────────────────

fn usize_arg(args: &Value, keys: &[&str]) -> Option<usize> {
    keys.iter()
        .find_map(|k| args.get(*k).and_then(Value::as_u64))
        .and_then(|v| usize::try_from(v).ok())
}

struct ReadPayload {
    bytes: Vec<u8>,
    truncated: bool,
    total_bytes: u64,
    local_meta: Option<(PathBuf, Option<i128>)>,
}

fn read_single_file(
    rel: &str,
    args: &Value,
    read: &impl Fn(&str, usize) -> Result<ReadPayload, String>,
    dedup: Option<&ReadDedupContext<'_>>,
) -> Result<String, String> {
    let range_key = ReadRangeKey::from_args(args);
    let max_bytes = range_key.max_bytes;
    let start_line = range_key.start_line;
    let end_line = range_key.end_line;
    let max_lines = range_key.max_lines;

    // If a line range beyond the default byte window is explicitly requested,
    // allow reading up to HARD_READ_MAX_BYTES before slicing the requested lines.
    let read_cap = if start_line.is_some() || end_line.is_some() {
        HARD_READ_MAX_BYTES
    } else {
        max_bytes
    };
    let payload = read(rel, read_cap)?;
    let bytes = payload.bytes;
    let byte_truncated = payload.truncated;
    let total_bytes = payload.total_bytes;
    if looks_binary(&bytes) {
        return Err(format!(
            "Error reading {rel}: binary file detected ({total_bytes} bytes)"
        ));
    }

    let content_sha256: Option<[u8; 32]> = if dedup.is_some() && payload.local_meta.is_some() {
        Some(Sha256::digest(&bytes).into())
    } else {
        None
    };

    let matched_dedup_receipt = if let (Some(ctx), Some((resolved, mtime_ns)), Some(sha)) =
        (dedup, payload.local_meta.as_ref(), content_sha256.as_ref())
    {
        ctx.tracker.lock().ok().and_then(|tracker| {
            tracker
                .lookup_fresh(
                    resolved,
                    &range_key,
                    *mtime_ns,
                    total_bytes,
                    sha,
                    ctx.compaction_epoch,
                )
                .map(|entry| {
                    format!(
                        "[unchanged: {rel} {}, sha256={}, already in context at call {}]",
                        range_key.format_label(),
                        short_sha256_hex(&entry.content_sha256),
                        entry.call_id
                    )
                })
        })
    } else {
        None
    };

    // Fast path for full-file hits when receipt is strictly shorter than the raw file bytes.
    if let Some(ref receipt) = matched_dedup_receipt {
        if range_key.is_full_file() && !byte_truncated && receipt.len() < bytes.len() {
            return Ok(receipt.clone());
        }
    }

    let text = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = text.lines().collect();

    let (result_text, enclosing_full_file) = if range_key.is_full_file() {
        if all_lines.len() <= DEFAULT_READ_MAX_LINES && !byte_truncated {
            (text.into_owned(), true)
        } else {
            let mut out: String = all_lines
                .iter()
                .take(DEFAULT_READ_MAX_LINES)
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            if out.len() > max_bytes {
                let mut cut = max_bytes;
                while cut > 0 && !out.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.truncate(cut);
            }
            out.push_str(&format!(
                "\n[truncated: showing bounded preview of {rel} ({total_bytes} bytes total)]"
            ));
            (out, false)
        }
    } else {
        let start_idx = start_line.unwrap_or(1).saturating_sub(1);
        let end_idx = match (end_line, max_lines) {
            (Some(end), _) => end.min(all_lines.len()),
            (None, Some(lim)) => start_idx.saturating_add(lim).min(all_lines.len()),
            (None, None) => start_idx
                .saturating_add(DEFAULT_READ_MAX_LINES)
                .min(all_lines.len()),
        };
        if start_idx >= all_lines.len() || start_idx >= end_idx {
            (
                format!(
                    "File: {rel} (0 lines in requested range; {} total lines)",
                    all_lines.len()
                ),
                false,
            )
        } else {
            let mut out = String::new();
            let mut produced_bytes = 0usize;
            let mut line_truncated = false;
            for (offset, line) in all_lines[start_idx..end_idx].iter().enumerate() {
                let formatted = format!("{:>4}\t{line}\n", start_idx + offset + 1);
                if produced_bytes + formatted.len() > max_bytes && !out.is_empty() {
                    line_truncated = true;
                    break;
                }
                out.push_str(&formatted);
                produced_bytes += formatted.len();
            }
            if line_truncated || byte_truncated {
                out.push_str(&format!("[truncated at byte limit {max_bytes}]\n"));
            }
            (out, false)
        }
    };

    // Never emit a dedup receipt that is larger than (or equal to) the text it replaces.
    if let Some(receipt) = matched_dedup_receipt {
        if receipt.len() < result_text.len() {
            return Ok(receipt);
        }
    }

    if let (Some(ctx), Some((resolved, mtime_ns)), Some(sha)) =
        (dedup, payload.local_meta, content_sha256)
    {
        if let Ok(mut tracker) = ctx.tracker.lock() {
            tracker.record_read(
                resolved,
                range_key,
                SeenReadEntry {
                    content_sha256: sha,
                    mtime_ns,
                    size: total_bytes,
                    call_id: ctx.call_id.to_owned(),
                    compaction_epoch: ctx.compaction_epoch,
                    enclosing_full_file,
                },
            );
        }
    }

    Ok(result_text)
}

/// Execute `read_file` / `read_files`. Returns `(output, is_error)`.
pub fn tool_read_file(workspace: &Path, args: &Value) -> (String, bool) {
    tool_read_file_with(workspace, args, |_, _| {
        Err("This conversation cannot read registered workspaces.".into())
    })
}

pub(super) fn tool_read_file_with(
    workspace: &Path,
    args: &Value,
    registered_read: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> (String, bool) {
    tool_read_file_with_dedup(workspace, args, None, registered_read)
}

pub(super) fn tool_read_file_with_dedup(
    workspace: &Path,
    args: &Value,
    dedup: Option<&ReadDedupContext<'_>>,
    registered_read: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> (String, bool) {
    read_files_with(
        args,
        |rel, read_cap| {
            if rel.starts_with(WORKSPACE_URI_PREFIX) {
                return read_prefix(rel, read_cap, &registered_read);
            }
            let resolved = resolve_confined_path(workspace, rel)?;
            let metadata =
                fs::metadata(&resolved).map_err(|err| format!("Error reading {rel}: {err}"))?;
            if metadata.is_dir() {
                return Err(format!("Error reading {rel}: path is a directory"));
            }
            let (bytes, truncated) = read_bounded_bytes(&resolved, read_cap)
                .map_err(|err| format!("Error reading {rel}: {err}"))?;
            let mtime_ns = metadata_mtime_ns(&metadata);
            Ok(ReadPayload {
                bytes,
                truncated,
                total_bytes: metadata.len(),
                local_meta: Some((resolved, mtime_ns)),
            })
        },
        dedup,
    )
}

pub(super) fn tool_read_file_with_prefix(
    args: &Value,
    reader: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> (String, bool) {
    read_files_with(
        args,
        |relative, limit| read_prefix(relative, limit, &reader),
        None,
    )
}

fn read_prefix(
    relative: &str,
    limit: usize,
    reader: &impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> Result<ReadPayload, String> {
    let prefix =
        reader(relative, limit).map_err(|error| format!("Error reading {relative}: {error}"))?;
    let truncated = prefix.total_bytes > prefix.bytes.len() as u64;
    Ok(ReadPayload {
        bytes: prefix.bytes,
        truncated,
        total_bytes: prefix.total_bytes,
        local_meta: None,
    })
}

fn read_files_with(
    args: &Value,
    read: impl Fn(&str, usize) -> Result<ReadPayload, String>,
    dedup: Option<&ReadDedupContext<'_>>,
) -> (String, bool) {
    let reads = args.get("reads").and_then(Value::as_array);
    let paths = args.get("paths").and_then(Value::as_array);
    if let Some(entries) = reads.or(paths) {
        let key = if reads.is_some() { "reads" } else { "paths" };
        if entries.is_empty() {
            return (
                format!("Error: read_files {key} array must not be empty"),
                true,
            );
        }
        let mut sections = Vec::with_capacity(entries.len());
        let mut any_error = false;
        for entry in entries {
            let (path, options) = if reads.is_some() {
                (entry.get("path").and_then(Value::as_str), entry)
            } else {
                (entry.as_str(), args)
            };
            let Some(rel) = path else {
                any_error = true;
                sections.push(if reads.is_some() {
                    "Error: reads entry requires a string path".into()
                } else {
                    "Error: paths entry must be a string".into()
                });
                continue;
            };
            match read_single_file(rel, options, &read, dedup) {
                Ok(text) => sections.push(format!("=== {rel} ===\n{text}")),
                Err(err) => {
                    any_error = true;
                    sections.push(err);
                }
            }
        }
        return (sections.join("\n"), any_error);
    }
    let Some(rel) = args
        .get("path")
        .or_else(|| args.get("Path"))
        .and_then(Value::as_str)
    else {
        return ("Error: read_file requires path".into(), true);
    };
    match read_single_file(rel, args, &read, dedup) {
        Ok(text) => (text, false),
        Err(err) => (err, true),
    }
}

/// Execute `write_file` under the per-path sorted mutex with atomic replacement.
pub fn tool_write_file(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
    registered_mutate: impl FnOnce(WorkspaceMutationRequest) -> ToolRun,
) -> ToolRun {
    let Some(rel) = args
        .get("path")
        .or_else(|| args.get("Path"))
        .and_then(Value::as_str)
    else {
        return ToolRun::Finished {
            output: "Error: write_file requires path".into(),
            is_error: true,
        };
    };
    let content = args
        .get("content")
        .or_else(|| args.get("Content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let append = args
        .get("append")
        .or_else(|| args.get("Append"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let overwrite = args
        .get("overwrite")
        .or_else(|| args.get("Overwrite"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if rel.starts_with(WORKSPACE_URI_PREFIX) {
        return registered_mutate(WorkspaceMutationRequest {
            uri: rel.into(),
            operation: FileMutation::Write {
                content: content.into(),
                append,
                overwrite,
            },
        });
    }
    let (output, is_error) = write_local_file(workspace, mutex, rel, content, append, overwrite);
    ToolRun::Finished { output, is_error }
}

pub(super) fn post_edit_json_note(rel: &str, before: Option<&str>, after: &str) -> Option<String> {
    let lower = rel.to_ascii_lowercase();
    if !(lower.ends_with(".json") || lower.ends_with(".jsonc")) {
        return None;
    }
    let note = tofu_project::post_edit_checks::json_check(rel, before, after);
    let trimmed = note.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Collect canonicalized local file paths targeted by a `read_file` / `read_files` call.
pub(super) fn collect_read_paths(workspace: &Path, args: &Value) -> Vec<PathBuf> {
    let mut raw_paths: Vec<&str> = Vec::new();
    if let Some(reads) = args.get("reads").and_then(Value::as_array) {
        for item in reads {
            if let Some(p) = item.get("path").and_then(Value::as_str) {
                raw_paths.push(p);
            }
        }
    } else if let Some(paths) = args.get("paths").and_then(Value::as_array) {
        for item in paths {
            if let Some(p) = item.as_str() {
                raw_paths.push(p);
            }
        }
    } else if let Some(p) = args
        .get("path")
        .or_else(|| args.get("Path"))
        .and_then(Value::as_str)
    {
        raw_paths.push(p);
    }
    raw_paths
        .into_iter()
        .filter(|p| !p.starts_with(WORKSPACE_URI_PREFIX))
        .filter_map(|p| resolve_confined_path(workspace, p).ok())
        .collect()
}

/// Collect `(rel_path, resolved_path)` pairs targeted by an `edit_file` / `multi_edit` call.
pub(super) fn collect_edit_paths(workspace: &Path, args: &Value) -> Vec<(String, PathBuf)> {
    let Ok(edits) = parse_edits(args) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for edit in edits {
        if edit.rel_path.starts_with(WORKSPACE_URI_PREFIX) {
            continue;
        }
        if let Ok(resolved) = resolve_confined_path(workspace, &edit.rel_path) {
            if seen.insert(resolved.clone()) {
                out.push((edit.rel_path, resolved));
            }
        }
    }
    out
}

fn write_local_file(
    workspace: &Path,
    mutex: &FileEditMutex,
    rel: &str,
    content: &str,
    append: bool,
    overwrite: bool,
) -> (String, bool) {
    let target = match resolve_confined_path(workspace, rel) {
        Ok(p) => p,
        Err(err) => return (format!("Error writing {rel}: {err}"), true),
    };

    let _guard = mutex.lock_paths(std::slice::from_ref(&target));
    // Re-resolve after acquiring mutex to guard against concurrent symlink swap.
    let rechecked = match resolve_confined_path(workspace, rel) {
        Ok(p) if p == target => p,
        Ok(_) => {
            return (
                format!("Error writing {rel}: target path changed before write"),
                true,
            );
        }
        Err(err) => return (format!("Error writing {rel}: {err}"), true),
    };

    if !append && !overwrite && rechecked.exists() {
        return (
            format!("Error writing {rel}: file already exists and overwrite is false"),
            true,
        );
    }

    let previous_text = if rechecked.exists() {
        fs::read_to_string(&rechecked).ok()
    } else {
        None
    };

    let final_bytes = if append && rechecked.exists() {
        match fs::read(&rechecked) {
            Ok(mut existing) => {
                existing.extend_from_slice(content.as_bytes());
                existing
            }
            Err(err) => {
                return (
                    format!("Error reading existing {rel} for append: {err}"),
                    true,
                )
            }
        }
    } else {
        content.as_bytes().to_vec()
    };

    match atomic_write_file(&rechecked, &final_bytes) {
        Ok(()) => {
            let mut msg = format!("wrote {} bytes to {rel}", content.len());
            if let Ok(after_text) = std::str::from_utf8(&final_bytes) {
                if let Some(note) = post_edit_json_note(rel, previous_text.as_deref(), after_text) {
                    msg.push('\n');
                    msg.push_str(&note);
                }
            }
            (msg, false)
        }
        Err(err) => (format!("Error writing {rel}: {err}"), true),
    }
}

pub(super) struct ParsedEdit {
    pub(super) rel_path: String,
    pub(super) edit: TextEdit,
}

fn parse_edit_entry(default_path: Option<&str>, obj: &Value) -> Result<ParsedEdit, String> {
    if let Some(op) = obj.get("operation") {
        if let Some(err) =
            crate::tools_catalog::tool_catalog::project_retired_edit_operation_error(op)
        {
            return Err(err);
        }
    }
    let rel_path = obj
        .get("path")
        .or_else(|| obj.get("Path"))
        .and_then(Value::as_str)
        .or(default_path)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "edit_file requires path".to_owned())?;
    let target = obj
        .get("anchor")
        .or_else(|| obj.get("target"))
        .or_else(|| obj.get("Target"))
        .or_else(|| obj.get("old_str"))
        .or_else(|| obj.get("old_text"))
        .or_else(|| obj.get("old_string"))
        .and_then(Value::as_str)
        .ok_or_else(|| "edit_file requires anchor/target/old_str/old_text/old_string".to_owned())?;
    if target.is_empty() {
        return Err("edit_file target must not be empty".to_owned());
    }
    let replacement = obj
        .get("content")
        .or_else(|| obj.get("replacement"))
        .or_else(|| obj.get("Replacement"))
        .or_else(|| obj.get("new_str"))
        .or_else(|| obj.get("new_text"))
        .or_else(|| obj.get("new_string"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "edit_file requires content/replacement/new_str/new_text/new_string".to_owned()
        })?;
    let replace_all = obj
        .get("replace_all")
        .or_else(|| obj.get("replaceAll"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ParsedEdit {
        rel_path: rel_path.to_owned(),
        edit: TextEdit {
            target: target.to_owned(),
            replacement: replacement.to_owned(),
            replace_all,
        },
    })
}

/// Route an exact/drift-tolerant edit to one registered file or to the project filesystem.
pub fn tool_edit_file(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
    registered_mutate: impl FnOnce(WorkspaceMutationRequest) -> ToolRun,
) -> ToolRun {
    let edits = match parse_edits(args) {
        Ok(edits) => edits,
        Err(error) => {
            return ToolRun::Finished {
                output: format!("Error: {error}"),
                is_error: true,
            }
        }
    };
    if let Some(registered) = edits
        .iter()
        .find(|edit| edit.rel_path.starts_with(WORKSPACE_URI_PREFIX))
    {
        let uri = registered.rel_path.clone();
        if edits.iter().any(|edit| edit.rel_path != uri) {
            return ToolRun::RefusedBeforeEntry {
                reason: "Use one logical workspace file per edit call.".into(),
            };
        }
        return registered_mutate(WorkspaceMutationRequest {
            uri,
            operation: FileMutation::Edit {
                edits: edits.into_iter().map(|entry| entry.edit).collect(),
            },
        });
    }
    let atomic = args.get("atomic").and_then(Value::as_bool).unwrap_or(true);
    let (output, is_error) = edit_local_files(workspace, mutex, edits, atomic);
    ToolRun::Finished { output, is_error }
}

pub(super) fn parse_edits(args: &Value) -> Result<Vec<ParsedEdit>, String> {
    let default_path = args
        .get("path")
        .or_else(|| args.get("Path"))
        .and_then(Value::as_str);

    if let Some(batch) = args.get("edits").and_then(Value::as_array) {
        if batch.is_empty() {
            return Err("edit_file edits array must not be empty".into());
        }
        batch
            .iter()
            .map(|item| parse_edit_entry(default_path, item))
            .collect()
    } else {
        Ok(vec![parse_edit_entry(default_path, args)?])
    }
}

/// Apply single- or multi-file edits under sorted per-path mutexes using the
/// 6-rung drift-tolerant matching ladder (`tofu_project::edit_text::compute_diff`),
/// atomic rollback on partial multi-file write failure, and post-edit JSON checks.
fn edit_local_files(
    workspace: &Path,
    mutex: &FileEditMutex,
    edits: Vec<ParsedEdit>,
    atomic: bool,
) -> (String, bool) {
    let mut resolved_targets: Vec<PathBuf> = Vec::with_capacity(edits.len());
    for edit in &edits {
        match resolve_confined_path(workspace, &edit.rel_path) {
            Ok(p) => resolved_targets.push(p),
            Err(err) => return (format!("Error editing {}: {err}", edit.rel_path), true),
        }
    }

    // Acquire per-path mutexes in sorted order; NO workspace lease is taken.
    let _guard = mutex.lock_paths(&resolved_targets);

    // Revalidate resolved targets after acquiring mutexes.
    for (edit, expected) in edits.iter().zip(resolved_targets.iter()) {
        match resolve_confined_path(workspace, &edit.rel_path) {
            Ok(now) if &now == expected => {}
            Ok(_) => {
                return (
                    format!(
                        "Error editing {}: target path changed before edit started",
                        edit.rel_path
                    ),
                    true,
                );
            }
            Err(err) => return (format!("Error editing {}: {err}", edit.rel_path), true),
        }
    }

    // Load preimages and apply all edits in memory (all-or-nothing validation).
    let mut originals: HashMap<PathBuf, String> = HashMap::new();
    let mut buffers: HashMap<PathBuf, String> = HashMap::new();
    let mut total_replacements = 0usize;
    for (edit, path) in edits.iter().zip(resolved_targets.iter()) {
        if !buffers.contains_key(path) {
            let bytes = match fs::read(path) {
                Ok(b) => b,
                Err(err) => {
                    return (
                        format!("Error reading {} before edit: {err}", edit.rel_path),
                        true,
                    );
                }
            };
            if looks_binary(&bytes) {
                return (
                    format!(
                        "Error editing {}: refusing to edit binary file",
                        edit.rel_path
                    ),
                    true,
                );
            }
            let text = match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => {
                    return (
                        format!("Error editing {}: file is not valid UTF-8", edit.rel_path),
                        true,
                    );
                }
            };
            originals.insert(path.clone(), text.clone());
            buffers.insert(path.clone(), text);
        }
        let current = buffers.get_mut(path).expect("loaded above");
        let outcome = tofu_project::edit_text::compute_diff(
            current,
            &edit.rel_path,
            &edit.edit.target,
            &edit.edit.replacement,
            edit.edit.replace_all,
        );
        if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
            let err_msg = outcome
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("edit target not found");
            return (format!("Error editing {}: {err_msg}", edit.rel_path), true);
        }
        let next = outcome
            .get("new_content")
            .and_then(Value::as_str)
            .unwrap_or(current.as_str())
            .to_owned();
        let count = outcome.get("count").and_then(Value::as_u64).unwrap_or(1) as usize;
        *current = next;
        total_replacements += count;
    }

    // Atomically publish each modified file in deterministic sorted path order.
    // On partial IO failure when `atomic=true`, roll back previously written files.
    let ordered_paths: BTreeSet<PathBuf> = buffers.keys().cloned().collect();
    let mut published: Vec<PathBuf> = Vec::with_capacity(ordered_paths.len());
    let mut post_notes: Vec<String> = Vec::new();
    for path in &ordered_paths {
        let updated = &buffers[path];
        if let Err(err) = atomic_write_file(path, updated.as_bytes()) {
            let rel = workspace_relative_display(workspace, path);
            if atomic && !published.is_empty() {
                for prev in published.iter().rev() {
                    if let Some(orig) = originals.get(prev) {
                        let _ = atomic_write_file(prev, orig.as_bytes());
                    }
                }
                return (
                    format!(
                        "Error writing edited {rel}: {err} (rolled back {} previously written file(s))",
                        published.len()
                    ),
                    true,
                );
            }
            return (format!("Error writing edited {rel}: {err}"), true);
        }
        published.push(path.clone());
        let rel = workspace_relative_display(workspace, path);
        if let Some(note) =
            post_edit_json_note(&rel, originals.get(path).map(String::as_str), updated)
        {
            post_notes.push(note);
        }
    }

    let summary_target = if ordered_paths.len() == 1 {
        workspace_relative_display(workspace, ordered_paths.iter().next().unwrap())
    } else {
        format!("{} files", ordered_paths.len())
    };
    let mut receipt = format!("applied {total_replacements} replacement(s) to {summary_target}");
    if !post_notes.is_empty() {
        receipt.push('\n');
        receipt.push_str(&post_notes.join("\n"));
    }
    (receipt, false)
}

/// Execute `delete_file` strictly within `workspace` under the per-path mutex.
pub fn tool_delete_file(workspace: &Path, mutex: &FileEditMutex, args: &Value) -> (String, bool) {
    let Some(rel) = args
        .get("path")
        .or_else(|| args.get("Path"))
        .and_then(Value::as_str)
    else {
        return ("Error: delete_file requires path".into(), true);
    };
    let target = match resolve_confined_path(workspace, rel) {
        Ok(p) => p,
        Err(err) => return (format!("Error deleting {rel}: {err}"), true),
    };
    let _guard = mutex.lock_paths(std::slice::from_ref(&target));
    let meta = match fs::symlink_metadata(&target) {
        Ok(m) => m,
        Err(err) => return (format!("Error deleting {rel}: {err}"), true),
    };
    if meta.is_dir() {
        return (
            format!("Error deleting {rel}: refusing to delete directory with delete_file"),
            true,
        );
    }
    match fs::remove_file(&target) {
        Ok(()) => (format!("deleted {rel}"), false),
        Err(err) => (format!("Error deleting {rel}: {err}"), true),
    }
}

/// Execute `move_file` strictly within `workspace` under sorted per-path mutexes.
pub fn tool_move_file(workspace: &Path, mutex: &FileEditMutex, args: &Value) -> (String, bool) {
    let Some(src_rel) = args
        .get("source")
        .or_else(|| args.get("from"))
        .or_else(|| args.get("src"))
        .and_then(Value::as_str)
    else {
        return ("Error: move_file requires source".into(), true);
    };
    let Some(dst_rel) = args
        .get("destination")
        .or_else(|| args.get("to"))
        .or_else(|| args.get("dst"))
        .and_then(Value::as_str)
    else {
        return ("Error: move_file requires destination".into(), true);
    };
    let overwrite = args
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let src = match resolve_confined_path(workspace, src_rel) {
        Ok(p) => p,
        Err(err) => return (format!("Error moving {src_rel}: {err}"), true),
    };
    let dst = match resolve_confined_path(workspace, dst_rel) {
        Ok(p) => p,
        Err(err) => return (format!("Error moving to {dst_rel}: {err}"), true),
    };
    let _guard = mutex.lock_paths(&[src.clone(), dst.clone()]);
    if !src.exists() {
        return (
            format!("Error moving {src_rel}: source does not exist"),
            true,
        );
    }
    if dst.exists() && !overwrite {
        return (
            format!("Error moving to {dst_rel}: destination already exists and overwrite is false"),
            true,
        );
    }
    if let Some(parent) = dst.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            return (
                format!("Error creating parent directory for {dst_rel}: {err}"),
                true,
            );
        }
    }
    match fs::rename(&src, &dst) {
        Ok(()) => (format!("moved {src_rel} -> {dst_rel}"), false),
        Err(err) => (format!("Error moving {src_rel} -> {dst_rel}: {err}"), true),
    }
}

/// Parse the 1-based `old_start` line number from a unified diff hunk header
/// (`@@ -old_start[,old_len] +new_start[,new_len] @@`). Returns `None` when
/// omitted or `0` (pure file creation).
fn parse_hunk_old_start(header: &str) -> Option<usize> {
    let rest = header.strip_prefix("@@ ")?;
    for token in rest.split_whitespace() {
        if let Some(old_spec) = token.strip_prefix('-') {
            let num_part = old_spec.split(',').next()?;
            let line = num_part.parse::<usize>().ok()?;
            return (line >= 1).then_some(line);
        }
    }
    None
}

/// Find unique closest index in `candidates` to `expected` (returns `Err` when
/// two candidates tie for minimum distance).
fn pick_closest_hunk_start(candidates: &[usize], expected: isize) -> Result<usize, Vec<usize>> {
    let mut best_dist = usize::MAX;
    let mut best: Vec<usize> = Vec::new();
    for &idx in candidates {
        let dist = (idx as isize - expected).unsigned_abs();
        if dist < best_dist {
            best_dist = dist;
            best.clear();
            best.push(idx);
        } else if dist == best_dist {
            best.push(idx);
        }
    }
    if best.len() == 1 {
        Ok(best[0])
    } else {
        Err(best)
    }
}

/// Execute `apply_patch`: applies a unified diff (single or multi-file `--- a/...` /
/// `+++ b/...` with `@@ -l,c +l,c @@` hunks) strictly inside `workspace` with
/// line-anchor disambiguation, drift-tolerant fallback via
/// `tofu_project::edit_text::compute_diff`, all-or-nothing hunk validation,
/// and atomic multi-file rollback under `FileEditMutex`.
pub fn tool_apply_patch(workspace: &Path, mutex: &FileEditMutex, args: &Value) -> (String, bool) {
    let (output, is_error, _) = tool_apply_patch_with_paths(workspace, mutex, args);
    (output, is_error)
}

pub(super) fn tool_apply_patch_with_paths(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
) -> (String, bool, Vec<(String, PathBuf)>) {
    let Some(patch_text) = args
        .get("patch")
        .or_else(|| args.get("diff"))
        .and_then(Value::as_str)
    else {
        return ("Error: apply_patch requires patch".into(), true, Vec::new());
    };
    if patch_text.trim().is_empty() {
        return (
            "Error: apply_patch patch must not be empty".into(),
            true,
            Vec::new(),
        );
    }

    struct Hunk {
        old_start: Option<usize>,
        old_lines: Vec<String>,
        new_lines: Vec<String>,
    }
    struct FilePatch {
        rel_path: String,
        is_create: bool,
        is_delete: bool,
        hunks: Vec<Hunk>,
    }

    let mut file_patches: Vec<FilePatch> = Vec::new();
    let lines: Vec<&str> = patch_text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("--- ") {
            let old_header = line
                .trim_start_matches("--- ")
                .split('\t')
                .next()
                .unwrap_or("")
                .trim();
            i += 1;
            if i >= lines.len() || !lines[i].starts_with("+++ ") {
                return (
                    "Error: malformed unified diff: expected +++ header after ---".into(),
                    true,
                    Vec::new(),
                );
            }
            let new_header = lines[i]
                .trim_start_matches("+++ ")
                .split('\t')
                .next()
                .unwrap_or("")
                .trim();
            i += 1;
            let is_create = old_header == "/dev/null";
            let is_delete = new_header == "/dev/null";
            let raw_rel = if is_delete { old_header } else { new_header };
            let rel_path = raw_rel
                .strip_prefix("a/")
                .or_else(|| raw_rel.strip_prefix("b/"))
                .unwrap_or(raw_rel)
                .to_owned();
            if rel_path.is_empty() || rel_path == "/dev/null" {
                return (
                    "Error: malformed unified diff: empty target file path".into(),
                    true,
                    Vec::new(),
                );
            }
            let mut hunks = Vec::new();
            while i < lines.len() && !lines[i].starts_with("--- ") && !lines[i].starts_with("diff ")
            {
                if lines[i].starts_with("@@ ") {
                    let old_start = parse_hunk_old_start(lines[i]);
                    i += 1;
                    let mut old_lines = Vec::new();
                    let mut new_lines = Vec::new();
                    while i < lines.len()
                        && !lines[i].starts_with("@@ ")
                        && !lines[i].starts_with("--- ")
                        && !lines[i].starts_with("diff ")
                    {
                        let l = lines[i];
                        if let Some(rest) = l.strip_prefix(' ') {
                            old_lines.push(rest.to_owned());
                            new_lines.push(rest.to_owned());
                        } else if let Some(rest) = l.strip_prefix('-') {
                            old_lines.push(rest.to_owned());
                        } else if let Some(rest) = l.strip_prefix('+') {
                            new_lines.push(rest.to_owned());
                        } else if l.starts_with("\\ No newline") {
                            // Standard unified diff trailer; skip.
                        } else {
                            // Treat unprefixed blank context line safely as context.
                            old_lines.push(l.to_owned());
                            new_lines.push(l.to_owned());
                        }
                        i += 1;
                    }
                    hunks.push(Hunk {
                        old_start,
                        old_lines,
                        new_lines,
                    });
                } else {
                    i += 1;
                }
            }
            file_patches.push(FilePatch {
                rel_path,
                is_create,
                is_delete,
                hunks,
            });
        } else {
            i += 1;
        }
    }

    if file_patches.is_empty() {
        return (
            "Error: apply_patch found no file headers (`--- ` / `+++ `)".into(),
            true,
            Vec::new(),
        );
    }

    let mut resolved_paths = Vec::with_capacity(file_patches.len());
    for fp in &file_patches {
        match resolve_confined_path(workspace, &fp.rel_path) {
            Ok(p) => resolved_paths.push(p),
            Err(err) => {
                return (
                    format!("Error applying patch to {}: {err}", fp.rel_path),
                    true,
                    Vec::new(),
                )
            }
        }
    }

    let _guard = mutex.lock_paths(&resolved_paths);
    let mut preimages: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
    let mut writes: Vec<(String, PathBuf, Option<String>)> = Vec::with_capacity(file_patches.len());

    for (fp, target) in file_patches.iter().zip(resolved_paths.iter()) {
        if !preimages.contains_key(target) {
            let snap = if target.exists() {
                if target.is_dir() {
                    return (
                        format!(
                            "Error reading {} for apply_patch: path is a directory",
                            fp.rel_path
                        ),
                        true,
                        Vec::new(),
                    );
                }
                match fs::read(target) {
                    Ok(bytes) => Some(bytes),
                    Err(err) => {
                        return (
                            format!("Error reading {} for apply_patch: {err}", fp.rel_path),
                            true,
                            Vec::new(),
                        )
                    }
                }
            } else {
                None
            };
            preimages.insert(target.clone(), snap);
        }

        if fp.is_delete {
            writes.push((fp.rel_path.clone(), target.clone(), None));
            continue;
        }

        let raw_current = if fp.is_create && preimages[target].is_none() {
            String::new()
        } else {
            let Some(bytes) = preimages[target].as_ref() else {
                return (
                    format!(
                        "Error reading {} for apply_patch: file does not exist",
                        fp.rel_path
                    ),
                    true,
                    Vec::new(),
                );
            };
            if looks_binary(bytes) {
                return (
                    format!(
                        "Error applying patch to {}: refusing to patch binary file",
                        fp.rel_path
                    ),
                    true,
                    Vec::new(),
                );
            }
            match String::from_utf8(bytes.clone()) {
                Ok(s) => s,
                Err(_) => {
                    return (
                        format!(
                            "Error applying patch to {}: file is not valid UTF-8",
                            fp.rel_path
                        ),
                        true,
                        Vec::new(),
                    )
                }
            }
        };

        let uses_crlf = raw_current.contains("\r\n");
        let norm_current = if uses_crlf {
            raw_current.replace("\r\n", "\n")
        } else {
            raw_current
        };
        let trailing_newline = norm_current.ends_with('\n') || fp.is_create;
        let body_without_trail = norm_current.strip_suffix('\n').unwrap_or(&norm_current);
        let mut file_lines: Vec<String> =
            if body_without_trail.is_empty() && norm_current.is_empty() {
                Vec::new()
            } else {
                body_without_trail.split('\n').map(str::to_owned).collect()
            };

        let mut line_offset: isize = 0;
        for (h_idx, hunk) in fp.hunks.iter().enumerate() {
            let old_len = hunk.old_lines.len();
            let new_len = hunk.new_lines.len();
            if old_len == 0 {
                let insert_at = match hunk.old_start {
                    Some(start) if !file_lines.is_empty() => ((start as isize - 1) + line_offset)
                        .clamp(0, file_lines.len() as isize)
                        as usize,
                    _ => file_lines.len(),
                };
                file_lines.splice(insert_at..insert_at, hunk.new_lines.iter().cloned());
                line_offset += new_len as isize;
                continue;
            }

            let exact_starts: Vec<usize> = if file_lines.len() >= old_len {
                (0..=file_lines.len() - old_len)
                    .filter(|&idx| file_lines[idx..idx + old_len] == hunk.old_lines[..])
                    .collect()
            } else {
                Vec::new()
            };

            if exact_starts.len() == 1 {
                let pos = exact_starts[0];
                file_lines.splice(pos..pos + old_len, hunk.new_lines.iter().cloned());
                line_offset += new_len as isize - old_len as isize;
                continue;
            }

            if exact_starts.len() > 1 {
                let Some(old_start) = hunk.old_start else {
                    let lines_list: Vec<String> =
                        exact_starts.iter().map(|i| (i + 1).to_string()).collect();
                    return (
                        format!(
                            "Error applying patch to {}: hunk {} is ambiguous (matches {} locations at lines {}); include a `@@ -<line>,... @@` line anchor or more surrounding context",
                            fp.rel_path,
                            h_idx + 1,
                            exact_starts.len(),
                            lines_list.join(", ")
                        ),
                        true,
                        Vec::new(),
                    );
                };
                let expected = (old_start as isize - 1) + line_offset;
                match pick_closest_hunk_start(&exact_starts, expected) {
                    Ok(pos) => {
                        file_lines.splice(pos..pos + old_len, hunk.new_lines.iter().cloned());
                        line_offset += new_len as isize - old_len as isize;
                        continue;
                    }
                    Err(tied) => {
                        let lines_list: Vec<String> =
                            tied.iter().map(|i| (i + 1).to_string()).collect();
                        return (
                            format!(
                                "Error applying patch to {}: hunk {} is ambiguous (equidistant matches at lines {} for anchor line {old_start})",
                                fp.rel_path,
                                h_idx + 1,
                                lines_list.join(", ")
                            ),
                            true,
                            Vec::new(),
                        );
                    }
                }
            }

            // Drift-tolerant fallback via `tofu_project::edit_text::compute_diff`
            // (handles trailing whitespace, CRLF, and uniform indentation drift).
            let old_block = hunk.old_lines.join("\n");
            let new_block = hunk.new_lines.join("\n");
            let joined = file_lines.join("\n");
            let outcome = tofu_project::edit_text::compute_diff(
                &joined,
                &fp.rel_path,
                &old_block,
                &new_block,
                false,
            );
            if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
                let updated = outcome
                    .get("new_content")
                    .and_then(Value::as_str)
                    .unwrap_or(&joined);
                file_lines = if updated.is_empty() {
                    Vec::new()
                } else {
                    updated.split('\n').map(str::to_owned).collect()
                };
                line_offset += new_len as isize - old_len as isize;
                continue;
            }

            // If drift-tolerant matching found multiple ambiguous locations AND
            // a line anchor is present, disambiguate among drift-matched windows
            // (trailing whitespace or uniform indent offset) closest to the anchor.
            if outcome.get("errorKind").and_then(Value::as_str) == Some("ambiguous_match") {
                if let Some(old_start) = hunk.old_start {
                    let drift_starts: Vec<usize> = if file_lines.len() >= old_len {
                        (0..=file_lines.len() - old_len)
                            .filter(|&idx| {
                                let window = &file_lines[idx..idx + old_len];
                                let trim_eq = window
                                    .iter()
                                    .zip(hunk.old_lines.iter())
                                    .all(|(a, b)| a.trim_end() == b.trim_end());
                                trim_eq
                                    || tofu_project::edit_text::uniform_indent_offset(
                                        &hunk.old_lines,
                                        window,
                                        false,
                                    )
                                    .is_some()
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let expected = (old_start as isize - 1) + line_offset;
                    if let Ok(pos) = pick_closest_hunk_start(&drift_starts, expected) {
                        let slice_text = file_lines[pos..pos + old_len].join("\n");
                        let local = tofu_project::edit_text::compute_diff(
                            &slice_text,
                            &fp.rel_path,
                            &old_block,
                            &new_block,
                            false,
                        );
                        if local.get("ok").and_then(Value::as_bool) == Some(true) {
                            let updated_slice = local
                                .get("new_content")
                                .and_then(Value::as_str)
                                .unwrap_or(&slice_text);
                            let replacement_lines: Vec<String> = if updated_slice.is_empty() {
                                Vec::new()
                            } else {
                                updated_slice.split('\n').map(str::to_owned).collect()
                            };
                            let rep_len = replacement_lines.len();
                            file_lines.splice(pos..pos + old_len, replacement_lines);
                            line_offset += rep_len as isize - old_len as isize;
                            continue;
                        }
                    }
                }
            }

            let detail = outcome
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("hunk did not match file contents");
            return (
                format!(
                    "Error applying patch to {}: hunk {} failed: {detail}",
                    fp.rel_path,
                    h_idx + 1
                ),
                true,
                Vec::new(),
            );
        }

        let mut rebuilt = file_lines.join("\n");
        if trailing_newline && !rebuilt.is_empty() && !rebuilt.ends_with('\n') {
            rebuilt.push('\n');
        }
        if uses_crlf {
            rebuilt = rebuilt.replace('\n', "\r\n");
        }
        writes.push((fp.rel_path.clone(), target.clone(), Some(rebuilt)));
    }

    // Publish every modified/created/deleted file atomically; on any partial I/O
    // failure, roll back every previously published path to its exact preimage.
    let mut published: Vec<PathBuf> = Vec::with_capacity(writes.len());
    let mut applied_files: Vec<String> = Vec::with_capacity(writes.len());
    let mut modified_paths: Vec<(String, PathBuf)> = Vec::new();
    let mut post_notes: Vec<String> = Vec::new();

    let rollback = |published: &[PathBuf], preimages: &HashMap<PathBuf, Option<Vec<u8>>>| {
        for prev in published.iter().rev() {
            match preimages.get(prev).and_then(|o| o.as_ref()) {
                Some(orig_bytes) => {
                    let _ = atomic_write_file(prev, orig_bytes);
                }
                None => {
                    let _ = fs::remove_file(prev);
                }
            }
        }
    };

    for (rel_hint, target, maybe_content) in writes {
        let rel = workspace_relative_display(workspace, &target);
        match maybe_content {
            Some(content) => {
                if let Err(err) = atomic_write_file(&target, content.as_bytes()) {
                    rollback(&published, &preimages);
                    let suffix = if published.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " (rolled back {} previously written file(s))",
                            published.len()
                        )
                    };
                    return (
                        format!("Error writing patched {rel}: {err}{suffix}"),
                        true,
                        Vec::new(),
                    );
                }
                let before_text = preimages
                    .get(&target)
                    .and_then(|opt| opt.as_deref())
                    .and_then(|bytes| std::str::from_utf8(bytes).ok());
                if let Some(note) = post_edit_json_note(&rel, before_text, &content) {
                    post_notes.push(note);
                }
                modified_paths.push((rel_hint, target.clone()));
            }
            None => {
                if target.exists() {
                    if let Err(err) = fs::remove_file(&target) {
                        rollback(&published, &preimages);
                        let suffix = if published.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " (rolled back {} previously written file(s))",
                                published.len()
                            )
                        };
                        return (
                            format!("Error deleting {rel} during apply_patch: {err}{suffix}"),
                            true,
                            Vec::new(),
                        );
                    }
                }
            }
        }
        published.push(target);
        applied_files.push(rel);
    }

    let mut receipt = format!(
        "applied patch to {} file(s): {}",
        applied_files.len(),
        applied_files.join(", ")
    );
    if !post_notes.is_empty() {
        receipt.push('\n');
        receipt.push_str(&post_notes.join("\n"));
    }
    (receipt, false, modified_paths)
}

#[cfg(test)]
mod read_dedup_tests {
    use super::*;
    use crate::engine::cancel::CancelToken;
    use crate::engine::ports::ToolPort;
    use crate::engine::tools::ProductionToolPort;
    use crate::engine::types::{ToolCall, ToolRun};
    use serde_json::json;

    #[test]
    fn fresh_unchanged_read_dedup_returns_receipt_and_invalidates_on_edit_and_compaction() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-read-dedup-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let body = concat!(
            "// sample.rs header documentation line for deterministic deduplication verification\n",
            "pub fn line2_compute(input: usize) -> usize { input.saturating_mul(2).saturating_add(1) }\n",
            "pub fn line3_combine(a: usize, b: usize) -> usize { a.saturating_add(b).saturating_mul(3) }\n",
            "pub fn line4_finish(val: usize) -> String { format!(\"computed-result-value={val}\") }\n",
        );
        std::fs::write(dir.join("sample.rs"), body).unwrap();

        let port = ProductionToolPort::new(dir.clone(), 1, "task-dedup", None, None);
        let cancel = CancelToken::new();

        // 1. Initial full read returns full file body.
        let r1 = port.run(
            &ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "sample.rs"}).to_string(),
            },
            &cancel,
        );
        let ToolRun::Finished {
            output: o1,
            is_error: false,
        } = r1
        else {
            panic!("expected successful first read");
        };
        assert_eq!(o1, body);

        // 2. Exact unchanged repeat returns concise dedup receipt citing call-1.
        let r2 = port.run(
            &ToolCall {
                id: "call-2".into(),
                name: "read_file".into(),
                arguments: json!({"path": "sample.rs"}).to_string(),
            },
            &cancel,
        );
        let ToolRun::Finished {
            output: o2,
            is_error: false,
        } = r2
        else {
            panic!("expected dedup receipt");
        };
        assert!(
            o2.starts_with("[unchanged: sample.rs full, sha256=")
                && o2.contains("already in context at call call-1]"),
            "unexpected dedup receipt: {o2}"
        );

        // 3. Ranged read enclosed by live full read also deduplicates cleanly.
        let r3 = port.run(
            &ToolCall {
                id: "call-3".into(),
                name: "read_file".into(),
                arguments: json!({"path": "sample.rs", "start_line": 2, "end_line": 3}).to_string(),
            },
            &cancel,
        );
        let ToolRun::Finished {
            output: o3,
            is_error: false,
        } = r3
        else {
            panic!("expected enclosed range dedup receipt");
        };
        assert!(
            o3.starts_with("[unchanged: sample.rs L2-L3, sha256=")
                && o3.contains("already in context at call call-1]"),
            "unexpected ranged dedup receipt: {o3}"
        );

        // 4. Context compaction advances epoch -> next read returns full content again.
        port.on_context_compacted();
        let r4 = port.run(
            &ToolCall {
                id: "call-4".into(),
                name: "read_file".into(),
                arguments: json!({"path": "sample.rs"}).to_string(),
            },
            &cancel,
        );
        let ToolRun::Finished {
            output: o4,
            is_error: false,
        } = r4
        else {
            panic!("expected full read after compaction");
        };
        assert_eq!(o4, body);

        // 5. Editing the file invalidates cached read -> next read returns updated content.
        let edit_run = port.run(
            &ToolCall {
                id: "call-edit".into(),
                name: "edit_file".into(),
                arguments: json!({
                    "path": "sample.rs",
                    "old_text": "line2_compute",
                    "new_text": "line2_edited"
                })
                .to_string(),
            },
            &cancel,
        );
        assert!(matches!(
            edit_run,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));

        let r5 = port.run(
            &ToolCall {
                id: "call-5".into(),
                name: "read_file".into(),
                arguments: json!({"path": "sample.rs"}).to_string(),
            },
            &cancel,
        );
        let ToolRun::Finished {
            output: o5,
            is_error: false,
        } = r5
        else {
            panic!("expected post-edit full read");
        };
        assert!(
            o5.contains("line2_edited"),
            "expected updated content: {o5}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
