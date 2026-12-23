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

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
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
/// Inline image transport ceiling aligned with OpenAI / Anthropic / Gemini
/// multimodal image request limits (20 MiB).
pub const MAX_INLINE_IMAGE_BYTES: usize = 20 * 1024 * 1024;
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

/// POSIX / Linux `SYMLOOP_MAX` symlink expansion limit (external OS contract).
const POSIX_SYMLOOP_MAX: usize = 40;

#[derive(Clone, Debug)]
enum PathToken {
    Prefix(OsString),
    RootDir,
    ParentDir,
    Normal(OsString),
}

#[derive(Clone, Debug)]
struct PendingComponent {
    token: PathToken,
    from_symlink: bool,
}

/// Resolve `raw_path` strictly inside `workspace_root`, refusing `..` escapes,
/// absolute escapes, NUL bytes, symlink loops, and symlinks pointing outside
/// the workspace (including chained dangling symlinks). Always returns the
/// rebuilt canonicalized path (never a raw symlink path).
pub fn resolve_confined_path(workspace_root: &Path, raw_path: &str) -> Result<PathBuf, String> {
    if raw_path.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    if raw_path.bytes().any(|b| b == 0) {
        return Err("path must not contain NUL bytes".to_owned());
    }
    let canonical_root = fs::canonicalize(workspace_root).map_err(|err| {
        format!(
            "workspace root unavailable ({}): {err}",
            workspace_root.display()
        )
    })?;

    let raw = Path::new(raw_path);
    let initial_rel = if raw.is_absolute() {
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
        if let Ok(stripped) = normalized.strip_prefix(&canonical_root) {
            stripped.to_path_buf()
        } else if let Ok(stripped) = normalized.strip_prefix(workspace_root) {
            // Also compare against non-canonical workspace_root in case workspace_root itself is behind a symlink.
            stripped.to_path_buf()
        } else {
            return Err(format!("path {raw_path:?} escapes workspace root"));
        }
    } else {
        normalize_relative(raw)?
    };

    // Walk components left-to-right, expanding symlink hops up to
    // `POSIX_SYMLOOP_MAX` and canonicalizing the parent directory at every hop
    // so `..` after a symlinked directory and chained dangling symlinks cannot
    // bypass confinement.
    let mut queue: VecDeque<PendingComponent> = initial_rel
        .components()
        .filter_map(|comp| match comp {
            Component::Normal(name) => Some(PendingComponent {
                token: PathToken::Normal(name.to_os_string()),
                from_symlink: false,
            }),
            _ => None,
        })
        .collect();
    let mut resolved = canonical_root.clone();
    let mut deepest_existing = canonical_root.clone();
    let mut last_is_dir = canonical_root.is_dir();
    let mut symlink_hops: usize = 0;
    let mut saw_symlink = false;
    let mut dangling_symlink = false;
    let mut in_missing_tail = false;

    while let Some(item) = queue.pop_front() {
        match item.token {
            PathToken::Prefix(prefix) => {
                resolved.clear();
                resolved.push(prefix);
                deepest_existing = resolved.clone();
                last_is_dir = true;
                in_missing_tail = false;
            }
            PathToken::RootDir => {
                if !matches!(
                    resolved.components().next_back(),
                    Some(Component::Prefix(_))
                ) {
                    resolved.clear();
                }
                resolved.push(Component::RootDir.as_os_str());
                deepest_existing = resolved.clone();
                last_is_dir = true;
                in_missing_tail = false;
            }
            PathToken::ParentDir => {
                if in_missing_tail {
                    return Err(format!(
                        "path {raw_path:?} escapes workspace via dangling symlink"
                    ));
                }
                if !last_is_dir {
                    return Err(format!(
                        "cannot resolve path {raw_path:?}: parent component is not a directory"
                    ));
                }
                resolved.pop();
                deepest_existing = resolved.clone();
                last_is_dir = true;
            }
            PathToken::Normal(name) => {
                if in_missing_tail {
                    resolved.push(name);
                    continue;
                }
                let next = resolved.join(&name);
                match fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        symlink_hops += 1;
                        if symlink_hops > POSIX_SYMLOOP_MAX {
                            return Err(format!(
                                "path {raw_path:?} exceeds maximum symlink depth ({POSIX_SYMLOOP_MAX}); possible symlink loop"
                            ));
                        }
                        saw_symlink = true;
                        let canon_parent = fs::canonicalize(&resolved)
                            .map_err(|err| format!("cannot resolve path {raw_path:?}: {err}"))?;
                        resolved = canon_parent;
                        deepest_existing = resolved.clone();
                        last_is_dir = true;
                        let target = fs::read_link(resolved.join(&name))
                            .map_err(|err| format!("unreadable symlink {raw_path:?}: {err}"))?;
                        if target.as_os_str().is_empty() {
                            return Err(format!("unreadable symlink {raw_path:?}: empty target"));
                        }
                        for comp in target.components().rev() {
                            let token = match comp {
                                Component::Prefix(p) => {
                                    PathToken::Prefix(p.as_os_str().to_os_string())
                                }
                                Component::RootDir => PathToken::RootDir,
                                Component::CurDir => continue,
                                Component::ParentDir => PathToken::ParentDir,
                                Component::Normal(p) => PathToken::Normal(p.to_os_string()),
                            };
                            queue.push_front(PendingComponent {
                                token,
                                from_symlink: true,
                            });
                        }
                    }
                    Ok(meta) => {
                        last_is_dir = meta.is_dir();
                        resolved = next;
                        deepest_existing = resolved.clone();
                    }
                    Err(err)
                        if err.kind() == io::ErrorKind::NotFound
                            || (!last_is_dir && err.kind() == io::ErrorKind::NotADirectory) =>
                    {
                        in_missing_tail = true;
                        if item.from_symlink {
                            dangling_symlink = true;
                        }
                        resolved = next;
                    }
                    Err(err) => {
                        return Err(format!("cannot resolve path {raw_path:?}: {err}"));
                    }
                }
            }
        }
    }

    if !resolved.starts_with(&canonical_root) || !deepest_existing.starts_with(&canonical_root) {
        let msg = if saw_symlink && dangling_symlink {
            format!("path {raw_path:?} escapes workspace via dangling symlink")
        } else if saw_symlink {
            format!("path {raw_path:?} escapes workspace via symlink")
        } else {
            format!("path {raw_path:?} escapes workspace root")
        };
        return Err(msg);
    }
    Ok(resolved)
}

/// Format `path` relative to an already-canonicalized `canonical_root`
/// without invoking `fs::canonicalize`.
pub fn relative_display_from_canonical(canonical_root: &Path, path: &Path) -> String {
    path.strip_prefix(canonical_root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Format `path` relative to canonical `workspace_root`.
pub fn workspace_relative_display(workspace_root: &Path, path: &Path) -> String {
    let canon_root =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    relative_display_from_canonical(&canon_root, path)
}

/// Resolve the main repository root for a linked Git worktree: the workspace
/// `.git` file carries `gitdir: <main>/.git/worktrees/<name>` (absolute or
/// relative to the worktree). Returns `None` for an ordinary checkout or any
/// other directory. Callers grant this root read-only so a Worker can inspect
/// canonical docs/contracts without gaining write access to the main checkout.
pub fn linked_worktree_main_root(workspace: &Path) -> Option<PathBuf> {
    let dot_git = workspace.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&dot_git).ok()?;
    let gitdir_str = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    let gitdir = {
        let p = PathBuf::from(gitdir_str);
        if p.is_absolute() {
            p
        } else {
            workspace.join(p)
        }
    };
    let gitdir = fs::canonicalize(&gitdir).unwrap_or(gitdir);
    let parent_repo = gitdir.parent()?.parent()?.parent()?;
    layout_is_linked_worktree(parent_repo, &gitdir).then(|| parent_repo.to_path_buf())
}

/// Only the `<main>/.git/worktrees/<name>` layout qualifies. A plain repository
/// whose `.git` is a directory has no `.git` file, so this guard prevents a
/// crafted `gitdir:` from widening a workspace to an unrelated parent.
fn layout_is_linked_worktree(main_repo: &Path, gitdir: &Path) -> bool {
    main_repo.is_dir()
        && gitdir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "worktrees")
        && gitdir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|name| name == ".git")
}

// ── Atomic temp-file writer with sole fd ownership ───────────────────────────

/// Atomically replace `target` using a same-directory temp file with sole file
/// descriptor ownership:
/// - Exclusive creation (`create_new` + `O_NOFOLLOW` on Unix)
/// - Full write + `sync_all()` + explicit descriptor close BEFORE `rename`
/// - Unlink temp file on EVERY error path
/// - Best-effort parent directory `sync_all()` after rename
pub fn atomic_write_file(target: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_file_with_mode(target, data, None)
}

/// Atomically replace `target`, optionally applying an explicit POSIX mode
/// (e.g., restoring `0o755` vs `0o644` from a shadow-git checkpoint tree)
/// instead of inheriting the current target's mode.
pub fn atomic_write_file_with_mode(
    target: &Path,
    data: &[u8],
    explicit_mode: Option<u32>,
) -> io::Result<()> {
    atomic_write_inner(target, data, explicit_mode, || Ok(()))
}

/// Join independent prerequisites after the data is synced, but before the
/// new file becomes visible. A failed prerequisite discards the staged file.
pub(super) fn atomic_write_file_before_publish(
    target: &Path,
    data: &[u8],
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    atomic_write_inner(target, data, None, before_publish)
}

fn atomic_write_inner(
    target: &Path,
    data: &[u8],
    explicit_mode: Option<u32>,
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let staged = stage_write(target, data, explicit_mode)?;
    before_publish()?;
    staged.publish(target)?;
    sync_parent(write_parent(target));
    Ok(())
}

fn write_parent(target: &Path) -> &Path {
    target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync_parent(parent: &Path) {
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

// Own the name until rename succeeds. Never unlink a reused name after publish.
struct StagedWrite(Option<PathBuf>);

impl StagedWrite {
    fn publish(mut self, target: &Path) -> io::Result<()> {
        fs::rename(self.0.as_ref().expect("unpublished write"), target)?;
        self.0 = None;
        Ok(())
    }
}

impl Drop for StagedWrite {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn stage_write(target: &Path, data: &[u8], explicit_mode: Option<u32>) -> io::Result<StagedWrite> {
    #[cfg(not(unix))]
    let _ = explicit_mode;
    let parent = write_parent(target);
    fs::create_dir_all(parent)?;

    #[cfg(unix)]
    let existing_mode: Option<u32> = explicit_mode.map(|m| m & 0o7777).or_else(|| {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(target)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    });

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

    let staged = StagedWrite(Some(tmp_path));
    write_outcome?;
    Ok(staged)
}

// ── Binary detection & bounded read ──────────────────────────────────────────

/// Read a file with `O_NOFOLLOW` (closing symlink TOCTOU escapes after
/// [`resolve_confined_path`]) and one brief retry on FUSE rename-window `ENOENT`.
fn open_read_file(path: &Path) -> io::Result<File> {
    let mut attempt = 0;
    loop {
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
            Ok(f) => return Ok(f),
            Err(err) if err.kind() == io::ErrorKind::NotFound && attempt == 0 => {
                attempt += 1;
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err),
        }
    }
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

    fn line_bounds(&self) -> (usize, usize) {
        let start = self.start_line.unwrap_or(1).saturating_sub(1);
        let end = self.end_line.unwrap_or_else(|| {
            start.saturating_add(self.max_lines.unwrap_or(DEFAULT_READ_MAX_LINES))
        });
        (start, end)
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

/// Detected image format & optional pixel dimensions parsed purely from file
/// magic bytes and headers (zero external decoder subprocesses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectedImageInfo {
    pub mime: &'static str,
    pub dimensions: Option<(u32, u32)>,
}

/// Multimodal image block returned by `read_file` when a PNG, JPEG, WebP, or
/// GIF image is detected via magic bytes.
#[derive(Debug, Clone)]
pub struct ReadFileImageBlock {
    pub path: String,
    pub mime: &'static str,
    pub total_bytes: u64,
    pub dimensions: Option<(u32, u32)>,
    pub caption: String,
    pub image: crate::engine::types::MessageImage,
}

/// Full multimodal result of [`tool_read_file_multimodal`].
#[derive(Debug, Clone)]
pub struct ReadFileOutput {
    pub text: String,
    pub images: Vec<ReadFileImageBlock>,
    pub is_error: bool,
    pub(super) resolved_paths: Vec<PathBuf>,
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 {
        return None;
    }
    let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" if bytes.len() >= 30 => {
            let w = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let h = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8 " if bytes.len() >= 30 && bytes[23..26] == [0x9D, 0x01, 0x2A] => {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2F => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        _ => None,
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 1 < bytes.len() {
        while pos < bytes.len() && bytes[pos] != 0xFF {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        // EOI or SOS terminates header scan.
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        // Standalone markers carry no length field.
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            continue;
        }
        if pos + 2 > bytes.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[pos], bytes[pos + 1]]));
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        ) && pos + 7 <= bytes.len()
        {
            let h = u32::from(u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]));
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        pos += seg_len;
    }
    None
}

/// Detect PNG, JPEG, WebP, or GIF image files strictly from magic bytes.
pub fn detect_image_magic(bytes: &[u8]) -> Option<DetectedImageInfo> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(DetectedImageInfo {
            mime: "image/png",
            dimensions: parse_png_dimensions(bytes),
        });
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(DetectedImageInfo {
            mime: "image/jpeg",
            dimensions: parse_jpeg_dimensions(bytes),
        });
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(DetectedImageInfo {
            mime: "image/webp",
            dimensions: parse_webp_dimensions(bytes),
        });
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some(DetectedImageInfo {
            mime: "image/gif",
            dimensions: parse_gif_dimensions(bytes),
        });
    }
    None
}

/// Per-Turn exact tracker of seen workspace paths (for `enforce_read_before_edit`),
/// active-epoch file reads (for zero-hyperparameter fresh-unchanged dedup), and
/// verified multimodal images staged by `read_file`.
#[derive(Default)]
pub struct ReadFileTracker {
    seen_paths: HashSet<PathBuf>,
    seen_reads: HashMap<(PathBuf, ReadRangeKey), SeenReadEntry>,
    vision_disabled: bool,
    pending_images: Vec<(String, String, crate::engine::types::MessageImage)>,
}

impl ReadFileTracker {
    pub fn contains_path(&self, path: &Path) -> bool {
        self.seen_paths.contains(path)
    }

    /// Control whether `read_file` stages verified image bytes for multimodal
    /// vision injection (defaults to `true`; disable for known text-only models).
    pub fn set_vision_enabled(&mut self, enabled: bool) {
        self.vision_disabled = !enabled;
    }

    pub fn vision_enabled(&self) -> bool {
        !self.vision_disabled
    }

    /// Stage a verified image read during `read_file` for session-level vision injection.
    pub fn stage_image(
        &mut self,
        call_id: String,
        caption: String,
        image: crate::engine::types::MessageImage,
    ) {
        self.pending_images.push((call_id, caption, image));
    }

    /// Drain staged `read_file` images in arrival order.
    pub fn drain_staged_images(&mut self) -> Vec<(String, crate::engine::types::MessageImage)> {
        self.pending_images
            .drain(..)
            .map(|(_, caption, image)| (caption, image))
            .collect()
    }

    /// Clear any staged `read_file` images (e.g. discarded speculative batch).
    pub fn clear_staged_images(&mut self) {
        self.pending_images.clear();
    }

    /// Mark a path as seen in the session (for session-level `read_before_edit`
    /// continuity across turns without synthesizing a dedup hash entry).
    pub fn mark_path_seen(&mut self, path: PathBuf) {
        self.seen_paths.insert(path);
    }

    pub fn mark_seen_and_invalidate(&mut self, path: PathBuf) {
        self.invalidate_path(&path);
        self.seen_paths.insert(path);
    }

    pub fn invalidate_path(&mut self, path: &Path) {
        self.seen_reads.retain(|(p, _), _| p != path);
    }

    pub fn invalidate_all(&mut self) {
        self.seen_reads.clear();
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
    /// When true (e.g. child `tools.read_file` inside a JS PTC sandbox), never
    /// emit `[unchanged: ..., already in context]` stubs and never populate the
    /// LLM-context dedup cache — only record `mark_path_seen` for `read_before_edit`.
    pub mark_seen_only: bool,
}

// ── Tool handlers: read_file, write_file, edit_file ──────────────────────────

fn usize_arg(args: &Value, keys: &[&str]) -> Option<usize> {
    keys.iter()
        .find_map(|k| args.get(*k).and_then(Value::as_u64))
        .and_then(|v| usize::try_from(v).ok())
}

struct ReadPayload {
    bytes: Vec<u8>,
    skipped_lines: usize,
    truncated: bool,
    total_bytes: u64,
    local_meta: Option<(PathBuf, Option<i128>)>,
}

fn read_local_page(
    workspace: &Path,
    canonical_workspace: Option<&Path>,
    rel: &str,
    range: &ReadRangeKey,
) -> Result<ReadPayload, String> {
    let resolved = resolve_confined_path(workspace, rel)?;
    let read_error = |err: io::Error| format!("Error reading {rel}: {err}");
    let file = match open_read_file(&resolved) {
        Ok(file) => file,
        Err(_) if resolved.is_dir() => return Err(format_directory_read_error(rel, &resolved)),
        Err(err) => return Err(read_error(err)),
    };
    let metadata = file.metadata().map_err(read_error)?;
    if metadata.is_dir() {
        return Err(format_directory_read_error(rel, &resolved));
    }
    let total_bytes = metadata.len();
    // Bound the scan to this descriptor's snapshot even if the experiment
    // keeps appending. Never allocate a skipped line, however long it is.
    let mut reader = BufReader::new(file.take(total_bytes));
    let sample = reader.fill_buf().map_err(read_error)?;
    let mut skipped_lines = 0;
    let mut skipped_bytes = 0;
    let mut bytes = Vec::new();
    if detect_image_magic(sample).is_some() {
        if total_bytes > MAX_INLINE_IMAGE_BYTES as u64 {
            // The shared image handler will reject it from the header alone.
            bytes.extend_from_slice(sample);
        } else {
            reader.read_to_end(&mut bytes).map_err(read_error)?;
        }
    } else {
        if looks_binary(sample) {
            return Err(format!(
                "Error reading {rel}: binary file detected ({total_bytes} bytes)"
            ));
        }
        if sample.len() as u64 == total_bytes {
            // The initial buffer already contains the whole file. Preserve
            // exact line totals and full-file deduplication for small reads.
            bytes.extend_from_slice(sample);
        } else {
            let (start, end) = range.line_bounds();
            while skipped_lines < start {
                let n = reader.skip_until(b'\n').map_err(read_error)?;
                if n == 0 {
                    break;
                }
                skipped_bytes += n as u64;
                skipped_lines += 1;
            }
            let mut page = reader.take(range.max_bytes as u64);
            for _ in start..end {
                if page.read_until(b'\n', &mut bytes).map_err(read_error)? == 0 {
                    break;
                }
            }
        }
        if let Some(canon_ws) = canonical_workspace {
            super::lsp::warm_session_async_canonical(canon_ws, &resolved);
        } else {
            super::lsp::warm_session_async(workspace, &resolved);
        }
    }
    Ok(ReadPayload {
        truncated: skipped_bytes + (bytes.len() as u64) < total_bytes,
        bytes,
        skipped_lines,
        total_bytes,
        local_meta: Some((resolved, metadata_mtime_ns(&metadata))),
    })
}

fn render_text_page(
    rel: &str,
    range: &ReadRangeKey,
    page: &ReadPayload,
) -> Result<(String, bool), String> {
    use std::fmt::Write as _;
    let (start, end) = range.line_bounds();
    let max_bytes = range.max_bytes;
    let total_bytes = page.total_bytes;
    let remote_prefix = page.local_meta.is_none() && page.truncated;
    let partial_line = page.truncated && !page.bytes.is_empty() && !page.bytes.ends_with(b"\n");
    let text = match std::str::from_utf8(&page.bytes) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(e) if partial_line && e.error_len().is_none() => {
            String::from_utf8_lossy(&page.bytes[..e.valid_up_to()])
        }
        Err(_) => String::from_utf8_lossy(&page.bytes),
    };
    // A cut through the first code point after a newline must not turn the
    // previous complete line into a partial one.
    let partial_line = partial_line && !text.ends_with('\n');
    let available = page.skipped_lines + text.lines().count();
    if start >= available || start >= end {
        if remote_prefix {
            return Err(format!(
                "Error reading {rel}: requested lines unavailable in registered prefix ({} of {total_bytes} bytes)",
                page.bytes.len()
            ));
        }
        if page.truncated {
            return Err(format!(
                "Error reading {rel}: no complete text in requested range within {max_bytes} bytes"
            ));
        }
        if range.is_full_file() {
            return Ok((format!("[Showing 0 lines of {rel}]"), true));
        }
        return Ok((
            format!("File: {rel} (0 lines in requested range; {available} total lines)"),
            false,
        ));
    }

    let mut out = String::new();
    let mut shown_end = start;
    let mut incomplete = false;
    for line in text
        .lines()
        .skip(start - page.skipped_lines)
        .take(end - start)
    {
        let number = shown_end + 1;
        let partial = partial_line && number == available;
        let before = out.len();
        let _ = write!(out, "{number:>4}\t");
        if before != 0 && (partial || out.len() + line.len() + 1 > max_bytes) {
            out.truncate(before);
            break;
        }
        // Preserve the first-line preview even when a single record exceeds
        // the budget. Never advance a continuation past an incomplete line.
        let mut len = line.len().min(max_bytes);
        while !line.is_char_boundary(len) {
            len -= 1;
        }
        incomplete = partial || len < line.len();
        out.push_str(&line[..len]);
        out.push('\n');
        shown_end = number;
    }
    let complete = !page.truncated && !incomplete && shown_end == available;
    let start_line = start + 1;
    let _ = write!(out, "[Showing lines {start_line}-{shown_end} of ");
    if page.truncated {
        out.push_str(rel);
    } else {
        let _ = write!(out, "{available}");
    }
    let next = shown_end.saturating_add(1);
    if remote_prefix {
        let _ = write!(
            out,
            "; registered prefix of {} bytes, {total_bytes} bytes total",
            page.bytes.len()
        );
    }
    if incomplete {
        let _ = write!(out, "; line {shown_end} incomplete");
        if !remote_prefix {
            out.push_str(" — inspect this line with run_command");
        }
    } else if !complete && !remote_prefix {
        if range.is_full_file() || (range.end_line.is_none() && shown_end == end) {
            let _ = write!(out, "; {total_bytes} bytes total — next start_line={next}; pass start_line/end_line to read more");
        } else if shown_end < end {
            let _ = write!(
                out,
                "; truncated at byte limit {max_bytes} — next start_line={next}"
            );
        }
    }
    out.push(']');
    Ok((out, range.is_full_file() && complete))
}

fn read_single_file(
    rel: &str,
    args: &Value,
    read: &impl Fn(&str, usize, &ReadRangeKey) -> Result<ReadPayload, String>,
    dedup: Option<&ReadDedupContext<'_>>,
    staged_out: &mut Vec<ReadFileImageBlock>,
    resolved_paths: &mut Vec<PathBuf>,
) -> Result<String, String> {
    let range_key = ReadRangeKey::from_args(args);
    // Registered workspaces expose a bounded prefix rather than a file handle.
    let read_cap = if range_key.start_line.is_some() || range_key.end_line.is_some() {
        HARD_READ_MAX_BYTES
    } else {
        range_key.max_bytes
    };
    let mut payload = read(rel, read_cap, &range_key)?;
    if let Some((resolved, _)) = payload.local_meta.as_ref() {
        resolved_paths.push(resolved.clone());
    }
    if let Some(mut img_info) =
        detect_image_magic(&payload.bytes).filter(|_| payload.skipped_lines == 0)
    {
        if payload.total_bytes > MAX_INLINE_IMAGE_BYTES as u64 {
            return Err(format!(
                "Error reading {rel}: image file ({}, {} bytes) exceeds {} byte inline image limit",
                img_info.mime, payload.total_bytes, MAX_INLINE_IMAGE_BYTES
            ));
        }
        if payload.truncated && payload.local_meta.is_some() {
            return Err(format!("Error reading {rel}: image changed while reading"));
        }
        if payload.truncated {
            let full_cap = usize::try_from(payload.total_bytes).unwrap_or(MAX_INLINE_IMAGE_BYTES);
            payload = read(rel, full_cap, &range_key)?;
            if payload.truncated {
                return Err(format!(
                    "Error reading {rel}: image file ({}, {} bytes) exceeds readable inline byte ceiling",
                    img_info.mime, payload.total_bytes
                ));
            }
            if let Some(updated_info) = detect_image_magic(&payload.bytes) {
                img_info = updated_info;
            }
        }
        let dim_label = img_info
            .dimensions
            .map(|(w, h)| format!(", {w}x{h}"))
            .unwrap_or_default();
        let vision_enabled = dedup
            .and_then(|ctx| ctx.tracker.lock().ok().map(|t| t.vision_enabled()))
            .unwrap_or(true);
        let mark_seen_only = dedup.is_some_and(|ctx| ctx.mark_seen_only);
        let caption = format!(
            "read_file({rel}) [{}{dim_label}, {} bytes]",
            img_info.mime, payload.total_bytes
        );
        if let (Some(ctx), Some((resolved, _))) = (dedup, payload.local_meta.as_ref()) {
            if let Ok(mut tracker) = ctx.tracker.lock() {
                tracker.mark_path_seen(resolved.clone());
            }
        }
        if !vision_enabled {
            return Ok(format!(
                "[Image file: {rel} ({}{dim_label}, {} bytes) — active model does not support vision inputs; inspect metadata or analyze with tools]",
                img_info.mime, payload.total_bytes
            ));
        }
        let verified_img =
            super::media_inspect::build_verified_tool_image(img_info.mime, payload.bytes);
        if let Some(ctx) = dedup.filter(|_| !mark_seen_only) {
            if let Ok(mut tracker) = ctx.tracker.lock() {
                tracker.stage_image(
                    ctx.call_id.to_owned(),
                    caption.clone(),
                    verified_img.clone(),
                );
            }
        }
        staged_out.push(ReadFileImageBlock {
            path: rel.to_owned(),
            mime: img_info.mime,
            total_bytes: payload.total_bytes,
            dimensions: img_info.dimensions,
            caption,
            image: verified_img,
        });
        return Ok(format!(
            "[Image file: {rel} ({}{dim_label}, {} bytes) — attached as multimodal image]",
            img_info.mime, payload.total_bytes
        ));
    }

    let bytes = &payload.bytes;
    let byte_truncated = payload.truncated;
    let total_bytes = payload.total_bytes;
    if payload.local_meta.is_none() && looks_binary(bytes) {
        return Err(format!(
            "Error reading {rel}: binary file detected ({total_bytes} bytes)"
        ));
    }

    let content_sha256: Option<[u8; 32]> =
        if dedup.is_some_and(|ctx| !ctx.mark_seen_only) && payload.local_meta.is_some() {
            Some(Sha256::digest(bytes).into())
        } else {
            None
        };

    let matched_dedup_receipt = if let (Some(ctx), Some((resolved, mtime_ns)), Some(sha)) = (
        dedup.filter(|ctx| !ctx.mark_seen_only),
        payload.local_meta.as_ref(),
        content_sha256.as_ref(),
    ) {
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
                        "[unchanged: {rel} {}, sha256={}, already in context]",
                        range_key.format_label(),
                        short_sha256_hex(&entry.content_sha256),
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

    let (result_text, enclosing_full_file) = render_text_page(rel, &range_key, &payload)?;

    // Never emit a dedup receipt that is larger than (or equal to) the text it replaces.
    if let Some(receipt) = matched_dedup_receipt {
        if receipt.len() < result_text.len() {
            return Ok(receipt);
        }
    }

    if let (Some(ctx), Some((resolved, mtime_ns))) = (dedup, payload.local_meta) {
        if let Ok(mut tracker) = ctx.tracker.lock() {
            if ctx.mark_seen_only {
                tracker.mark_path_seen(resolved);
            } else if let Some(sha) = content_sha256 {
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
    }

    Ok(result_text)
}

/// Execute `read_file` / `read_files` and return both text output and any
/// verified multimodal image blocks detected by magic bytes (PNG/JPEG/WebP/GIF).
pub fn tool_read_file_multimodal(workspace: &Path, args: &Value) -> ReadFileOutput {
    tool_read_file_multimodal_with(workspace, args, None, |_, _| {
        Err("This conversation cannot read registered workspaces.".into())
    })
}

/// Execute `read_file` / `read_files`. Returns `(output, is_error)`.
pub fn tool_read_file(workspace: &Path, args: &Value) -> (String, bool) {
    let out = tool_read_file_multimodal(workspace, args);
    (out.text, out.is_error)
}

#[cfg(test)]
pub(super) fn tool_read_file_with_dedup(
    workspace: &Path,
    args: &Value,
    dedup: Option<&ReadDedupContext<'_>>,
    registered_read: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> (String, bool) {
    let out = tool_read_file_multimodal_with(workspace, args, dedup, registered_read);
    (out.text, out.is_error)
}

pub(super) fn tool_read_file_with_dedup_and_paths(
    workspace: &Path,
    args: &Value,
    dedup: Option<&ReadDedupContext<'_>>,
    registered_read: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> (String, bool, Vec<PathBuf>) {
    let out = tool_read_file_multimodal_with(workspace, args, dedup, registered_read);
    (out.text, out.is_error, out.resolved_paths)
}

fn format_directory_read_error(rel: &str, resolved: &Path) -> String {
    let Ok(read_dir) = fs::read_dir(resolved) else {
        return format!("Error reading {rel}: path is a directory");
    };
    let mut entries: Vec<String> = Vec::new();
    for entry in read_dir.flatten() {
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            name.push('/');
        }
        entries.push(name);
    }
    entries.sort();
    if entries.is_empty() {
        return format!("Error reading {rel}: path is a directory (empty)");
    }
    let total = entries.len();
    let mut listing = String::new();
    let mut shown = 0usize;
    for name in entries.iter().take(DEFAULT_READ_MAX_LINES) {
        let line = format!("  {name}\n");
        if listing.len() + line.len() > DEFAULT_READ_MAX_BYTES && !listing.is_empty() {
            break;
        }
        listing.push_str(&line);
        shown += 1;
    }
    let listing_trimmed = listing.trim_end_matches('\n');
    let suffix = if shown < total {
        format!(" (showing {shown} of {total})")
    } else {
        format!(" ({total})")
    };
    format!(
        "Error reading {rel}: path is a directory. Entries{suffix}:\n{listing_trimmed}\nPass a specific file path to `read_file`."
    )
}

fn tool_read_file_multimodal_with(
    workspace: &Path,
    args: &Value,
    dedup: Option<&ReadDedupContext<'_>>,
    registered_read: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> ReadFileOutput {
    let canonical_workspace = fs::canonicalize(workspace).ok();
    read_files_with(
        args,
        |rel, read_cap, range| {
            if rel.starts_with(WORKSPACE_URI_PREFIX) {
                return read_prefix(rel, read_cap, &registered_read);
            }
            read_local_page(workspace, canonical_workspace.as_deref(), rel, range)
        },
        dedup,
    )
}

pub(super) fn tool_read_file_with_prefix(
    args: &Value,
    reader: impl Fn(&str, usize) -> Result<FilePrefix, String>,
) -> (String, bool) {
    let out = read_files_with(
        args,
        |relative, limit, _| read_prefix(relative, limit, &reader),
        None,
    );
    (out.text, out.is_error)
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
        skipped_lines: 0,
        truncated,
        total_bytes: prefix.total_bytes,
        local_meta: None,
    })
}

fn read_files_with(
    args: &Value,
    read: impl Fn(&str, usize, &ReadRangeKey) -> Result<ReadPayload, String>,
    dedup: Option<&ReadDedupContext<'_>>,
) -> ReadFileOutput {
    let mut staged_images = Vec::new();
    let mut resolved_paths = Vec::new();
    let reads = args.get("reads").and_then(Value::as_array);
    let paths = args.get("paths").and_then(Value::as_array);
    if let Some(entries) = reads.or(paths) {
        let key = if reads.is_some() { "reads" } else { "paths" };
        if entries.is_empty() {
            return ReadFileOutput {
                text: format!("Error: read_files {key} array must not be empty"),
                images: staged_images,
                is_error: true,
                resolved_paths,
            };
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
            match read_single_file(
                rel,
                options,
                &read,
                dedup,
                &mut staged_images,
                &mut resolved_paths,
            ) {
                Ok(text) => sections.push(format!("=== {rel} ===\n{text}")),
                Err(err) => {
                    any_error = true;
                    sections.push(err);
                }
            }
        }
        return ReadFileOutput {
            text: sections.join("\n"),
            images: staged_images,
            is_error: any_error,
            resolved_paths,
        };
    }
    let Some(rel) = args
        .get("path")
        .or_else(|| args.get("Path"))
        .and_then(Value::as_str)
    else {
        return ReadFileOutput {
            text: "Error: read_file requires path".into(),
            images: staged_images,
            is_error: true,
            resolved_paths,
        };
    };
    match read_single_file(
        rel,
        args,
        &read,
        dedup,
        &mut staged_images,
        &mut resolved_paths,
    ) {
        Ok(text) => ReadFileOutput {
            text,
            images: staged_images,
            is_error: false,
            resolved_paths,
        },
        Err(err) => ReadFileOutput {
            text: err,
            images: staged_images,
            is_error: true,
            resolved_paths,
        },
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
    pub(super) start_line: Option<usize>,
    pub(super) end_line: Option<usize>,
    pub(super) symbol: Option<String>,
    pub(super) has_target: bool,
}

fn parse_optional_line_arg(
    obj: &Value,
    keys: &[&str],
    label: &str,
) -> Result<Option<usize>, String> {
    for &key in keys {
        if let Some(val) = obj.get(key) {
            if val.is_null() {
                continue;
            }
            let Some(n) = val.as_u64().and_then(|v| usize::try_from(v).ok()) else {
                return Err(format!(
                    "edit_file {label} must be a positive 1-based integer"
                ));
            };
            if n == 0 {
                return Err(
                    "edit_file start_line and end_line are 1-based and must be >= 1".to_owned(),
                );
            }
            return Ok(Some(n));
        }
    }
    Ok(None)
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
    let start_line =
        parse_optional_line_arg(obj, &["start_line", "startLine", "StartLine"], "start_line")?;
    let end_line = parse_optional_line_arg(obj, &["end_line", "endLine", "EndLine"], "end_line")?;
    if let (Some(s), Some(e)) = (start_line, end_line) {
        if s > e {
            return Err(format!(
                "edit_file start_line ({s}) must be <= end_line ({e})"
            ));
        }
    }
    let symbol = match obj.get("symbol").or_else(|| obj.get("Symbol")) {
        Some(val) if !val.is_null() => {
            let Some(raw) = val.as_str() else {
                return Err("edit_file symbol must be a non-empty string".to_owned());
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("edit_file symbol must not be empty".to_owned());
            }
            Some(trimmed.to_owned())
        }
        _ => None,
    };
    let raw_target = obj
        .get("anchor")
        .or_else(|| obj.get("target"))
        .or_else(|| obj.get("Target"))
        .or_else(|| obj.get("old_str"))
        .or_else(|| obj.get("old_text"))
        .or_else(|| obj.get("old_string"))
        .and_then(Value::as_str);
    let (target, has_target) = match raw_target {
        Some(t) => {
            if t.is_empty() {
                return Err("edit_file target must not be empty".to_owned());
            }
            (t.to_owned(), true)
        }
        None if symbol.is_some() => (String::new(), false),
        None => {
            return Err(
                "edit_file requires anchor/target/old_str/old_text/old_string (or symbol)"
                    .to_owned(),
            );
        }
    };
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
            target,
            replacement: replacement.to_owned(),
            replace_all,
        },
        start_line,
        end_line,
        symbol,
        has_target,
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
        if edits.iter().any(|edit| {
            edit.symbol.is_some() || edit.start_line.is_some() || edit.end_line.is_some()
        }) {
            return ToolRun::RefusedBeforeEntry {
                reason: "start_line/end_line/symbol scoping is supported for local workspace files only.".into(),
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

/// Closest line-window anchor found when an `edit_file` target does not match.
#[derive(Debug, Clone, PartialEq)]
pub struct ClosestAnchorHint {
    /// 1-based inclusive start line in the file.
    pub start_line: usize,
    /// 1-based inclusive end line in the file.
    pub end_line: usize,
    /// Similarity score in `[0.0, 1.0]`.
    pub similarity: f64,
    /// Numbered lines of the closest matching window.
    pub lines: Vec<(usize, String)>,
}

fn line_anchor_similarity(a: &str, b: &str) -> f64 {
    let at = a.trim();
    let bt = b.trim();
    if at.is_empty() && bt.is_empty() {
        return 0.5;
    }
    if at.is_empty() || bt.is_empty() {
        return 0.0;
    }
    if at == bt {
        return 1.0;
    }
    let a_chars: Vec<char> = at.chars().collect();
    let b_chars: Vec<char> = bt.chars().collect();
    let min_len = a_chars.len().min(b_chars.len());
    let max_len = a_chars.len().max(b_chars.len());
    let mut lcp = 0usize;
    while lcp < min_len && a_chars[lcp] == b_chars[lcp] {
        lcp += 1;
    }
    let rem = min_len - lcp;
    let mut lcs = 0usize;
    while lcs < rem && a_chars[a_chars.len() - 1 - lcs] == b_chars[b_chars.len() - 1 - lcs] {
        lcs += 1;
    }
    let affix_sim = (lcp + lcs) as f64 / max_len as f64;

    let mut tokens_a: HashMap<&str, usize> = HashMap::new();
    let mut total_a = 0usize;
    for tok in at.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if !tok.is_empty() {
            *tokens_a.entry(tok).or_insert(0) += 1;
            total_a += 1;
        }
    }
    let mut total_b = 0usize;
    let mut common = 0usize;
    for tok in bt.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if !tok.is_empty() {
            total_b += 1;
            if let Some(count) = tokens_a.get_mut(tok) {
                if *count > 0 {
                    *count -= 1;
                    common += 1;
                }
            }
        }
    }
    let token_sim = if total_a + total_b > 0 {
        (2.0 * common as f64) / ((total_a + total_b) as f64)
    } else {
        0.0
    };
    affix_sim.max(token_sim)
}

/// Locate the closest matching line window in `file_text` for a missed
/// `edit_file` `target` using an exact prefix/suffix + identifier-token line
/// similarity scan.
pub fn find_closest_anchor_window(file_text: &str, target: &str) -> Option<ClosestAnchorHint> {
    let norm_file = file_text.replace("\r\n", "\n");
    let norm_target = target.replace("\r\n", "\n");
    let file_lines: Vec<&str> = norm_file.split('\n').collect();
    let mut target_lines: Vec<&str> = norm_target.split('\n').collect();
    while target_lines.len() > 1 && target_lines.last().is_some_and(|l| l.is_empty()) {
        target_lines.pop();
    }
    if file_lines.is_empty()
        || target_lines.is_empty()
        || file_lines.iter().all(|l| l.trim().is_empty())
        || target_lines.iter().all(|l| l.trim().is_empty())
    {
        return None;
    }

    let win_len = target_lines.len().min(file_lines.len());
    let max_start = file_lines.len() - win_len;
    let file_trim: Vec<&str> = file_lines.iter().map(|l| l.trim()).collect();
    let target_trim: Vec<&str> = target_lines.iter().map(|l| l.trim()).collect();

    // Collect informative anchor tokens & line prefixes from the target to focus
    // candidate starts on huge files without skipping matches.
    let mut anchor_tokens: HashSet<&str> = HashSet::new();
    let mut anchor_prefixes: Vec<&str> = Vec::new();
    for line in &target_trim {
        if line.is_empty() {
            continue;
        }
        let pref_end = line
            .char_indices()
            .nth(8)
            .map_or(line.len(), |(idx, _)| idx);
        let pref = &line[..pref_end];
        if pref.chars().count() >= 4 {
            anchor_prefixes.push(pref);
        }
        for tok in line.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if tok.len() >= 3 {
                anchor_tokens.insert(tok);
            }
        }
    }

    let mut candidate_starts: BTreeSet<usize> = BTreeSet::new();
    if max_start <= 2_000 {
        for s in 0..=max_start {
            candidate_starts.insert(s);
        }
    } else {
        for (idx, line) in file_trim.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let hit = anchor_prefixes.iter().any(|p| line.contains(p))
                || line
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|tok| tok.len() >= 3 && anchor_tokens.contains(tok));
            if hit {
                let lo = idx.saturating_sub(win_len - 1);
                let hi = idx.min(max_start);
                for s in lo..=hi {
                    candidate_starts.insert(s);
                }
            }
        }
    }

    let length_scale = win_len as f64 / target_trim.len() as f64;
    let mut best_start = 0usize;
    let mut best_score = 0.0f64;

    for start in candidate_starts {
        let mut weighted_sum = 0.0f64;
        let mut weight_total = 0.0f64;
        for (k, tgt) in target_trim[..win_len].iter().enumerate() {
            let weight = if tgt.is_empty() { 0.25 } else { 1.0 };
            let exact_pos = line_anchor_similarity(file_trim[start + k], tgt);
            let mut line_best = exact_pos;
            if win_len >= 3 && exact_pos < 1.0 {
                if k > 0 {
                    line_best =
                        line_best.max(line_anchor_similarity(file_trim[start + k - 1], tgt) * 0.95);
                }
                if k + 1 < win_len {
                    line_best =
                        line_best.max(line_anchor_similarity(file_trim[start + k + 1], tgt) * 0.95);
                }
            }
            weighted_sum += line_best * weight;
            weight_total += weight;
        }
        let score = if weight_total > 0.0 {
            (weighted_sum / weight_total) * length_scale
        } else {
            0.0
        };
        if score > best_score {
            best_score = score;
            best_start = start;
        }
    }

    if best_score < 0.30 {
        return None;
    }

    let lines = file_lines[best_start..best_start + win_len]
        .iter()
        .enumerate()
        .map(|(offset, line)| (best_start + offset + 1, (*line).to_owned()))
        .collect();
    Some(ClosestAnchorHint {
        start_line: best_start + 1,
        end_line: best_start + win_len,
        similarity: best_score,
        lines,
    })
}

fn append_closest_anchor_hint(
    msg: &mut String,
    file_text: &str,
    target: &str,
    total_lines: usize,
    guidance: &str,
) {
    if let Some(hint) = find_closest_anchor_window(file_text, target) {
        let pct = (hint.similarity * 100.0).round() as u32;
        msg.push_str(&format!(
            "\nClosest match near lines {}–{} ({pct}% match):",
            hint.start_line, hint.end_line
        ));
        let preview_limit = 12usize;
        for (line_no, text) in hint.lines.iter().take(preview_limit) {
            msg.push_str(&format!("\n  {line_no:>4}\t{text}"));
        }
        if hint.lines.len() > preview_limit {
            msg.push_str(&format!(
                "\n  ... ({} more line(s) in matched window)",
                hint.lines.len() - preview_limit
            ));
        }
        let read_start = hint.start_line.saturating_sub(3).max(1);
        let read_end = hint.end_line.saturating_add(3).min(total_lines);
        msg.push_str(&format!(
            "\nInspect lines {read_start}-{read_end} with `read_file` or {guidance}."
        ));
    } else {
        msg.push_str(" Use `read_file` to inspect exact lines before retrying.");
    }
}

fn format_edit_not_found_error(
    rel_path: &str,
    file_text: &str,
    target: &str,
    scope: Option<(usize, usize)>,
) -> String {
    let total_lines = tofu_project::edit_text::split_logical_lines(file_text)
        .len()
        .max(1);
    let mut msg = match scope {
        Some((s, e)) => format!(
            "Error editing {rel_path} [match_not_found]: target not found in lines {s}-{e} of {rel_path} ({total_lines} lines total)."
        ),
        None => format!(
            "Error editing {rel_path} [match_not_found]: target not found in {rel_path} ({total_lines} lines)."
        ),
    };
    append_closest_anchor_hint(
        &mut msg,
        file_text,
        target,
        total_lines,
        "copy the exact lines above into `target`",
    );
    msg
}

fn format_patch_hunk_not_found_error(
    rel_path: &str,
    hunk_num: usize,
    file_text: &str,
    old_block: &str,
    reason: &str,
) -> String {
    let total_lines = tofu_project::edit_text::split_logical_lines(file_text)
        .len()
        .max(1);
    let mut msg = format!(
        "Error applying patch to {rel_path} [hunk_not_found]: hunk {hunk_num} failed: {reason} ({total_lines} lines)."
    );
    if !old_block.trim().is_empty() {
        append_closest_anchor_hint(
            &mut msg,
            file_text,
            old_block,
            total_lines,
            "update the patch hunk to match the exact lines above",
        );
    } else {
        msg.push_str(" Use `read_file` to inspect exact lines before retrying.");
    }
    msg
}

// ── Fail-Closed AST Symbol Targeting Helpers ─────────────────────────────────

fn normalize_symbol_separators(s: &str) -> String {
    s.trim().replace("::", ".")
}

/// Extract `Type::method` shorthand from Rust trait-impl qualified names
/// formatted as `<Type as Trait>::method`.
fn rust_trait_impl_shorthand(qname: &str) -> Option<String> {
    let rest = qname.strip_prefix('<')?;
    let (ty, after_as) = rest.split_once(" as ")?;
    let (_, member) = after_as.split_once(">::")?;
    Some(format!("{}::{}", ty.trim(), member.trim()))
}

fn format_symbol_candidates(candidates: &[&super::ast_parser::SymbolNode]) -> String {
    if candidates.is_empty() {
        return "  (no AST symbols found)".to_owned();
    }
    candidates
        .iter()
        .map(|s| {
            format!(
                "  - {} {} (L{}-L{})",
                s.kind.label(),
                s.qualified_name,
                s.start_line,
                s.end_line
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn match_ast_symbol_candidates<'a>(
    parsed: &'a super::ast_parser::ParsedFile,
    query: &str,
    scope_lines: Option<(usize, usize)>,
) -> (
    Vec<&'a super::ast_parser::SymbolNode>,
    Vec<&'a super::ast_parser::SymbolNode>,
) {
    let pool: Vec<&super::ast_parser::SymbolNode> = parsed
        .symbols
        .iter()
        .filter(|sym| match scope_lines {
            Some((lo, hi)) => sym.start_line <= hi && sym.end_line >= lo,
            None => true,
        })
        .collect();
    let q = query.trim();
    if q.is_empty() {
        return (Vec::new(), pool);
    }
    let q_norm = normalize_symbol_separators(q);

    // Tier 1: exact `qualified_name` match.
    let t1: Vec<_> = pool
        .iter()
        .copied()
        .filter(|sym| sym.qualified_name == q)
        .collect();
    if !t1.is_empty() {
        return (t1, pool);
    }

    // Tier 2: separator-normalized `qualified_name` (`::` <-> `.`) or Rust
    // `<Type as Trait>::method` -> `Type::method` shorthand.
    let t2: Vec<_> = pool
        .iter()
        .copied()
        .filter(|sym| {
            normalize_symbol_separators(&sym.qualified_name) == q_norm
                || rust_trait_impl_shorthand(&sym.qualified_name)
                    .is_some_and(|sh| normalize_symbol_separators(&sh) == q_norm)
        })
        .collect();
    if !t2.is_empty() {
        return (t2, pool);
    }

    // Tier 3: qualified suffix match on a segment boundary (e.g. `Engine::run`
    // matching `tofu::Engine::run`).
    if q_norm.contains('.') {
        let suffix = format!(".{q_norm}");
        let t3: Vec<_> = pool
            .iter()
            .copied()
            .filter(|sym| {
                normalize_symbol_separators(&sym.qualified_name).ends_with(&suffix)
                    || rust_trait_impl_shorthand(&sym.qualified_name)
                        .is_some_and(|sh| normalize_symbol_separators(&sh).ends_with(&suffix))
            })
            .collect();
        if !t3.is_empty() {
            return (t3, pool);
        }
    }

    // Tier 4: exact short symbol name (preferring non-Impl declarations over
    // bare `impl Type` blocks when both share `name == Type`).
    let t4_all: Vec<_> = pool.iter().copied().filter(|sym| sym.name == q).collect();
    if !t4_all.is_empty() {
        let non_impl: Vec<_> = t4_all
            .iter()
            .copied()
            .filter(|sym| sym.kind != super::ast_parser::SymbolKind::Impl)
            .collect();
        if !non_impl.is_empty() {
            return (non_impl, pool);
        }
        return (t4_all, pool);
    }

    (Vec::new(), pool)
}

fn resolve_ast_symbol<'a>(
    parsed: &'a super::ast_parser::ParsedFile,
    rel_path: &str,
    query: &str,
    scope_lines: Option<(usize, usize)>,
) -> Result<&'a super::ast_parser::SymbolNode, String> {
    let (matches, pool) = match_ast_symbol_candidates(parsed, query, scope_lines);
    match matches.len() {
        1 => Ok(matches[0]),
        0 => {
            let scope_note = match scope_lines {
                Some((lo, hi)) => format!(" within lines {lo}-{hi}"),
                None => String::new(),
            };
            Err(format!(
                "Error editing {rel_path} [symbol_not_found]: symbol {query:?} not found{scope_note} in {rel_path}. Available symbols:\n{}",
                format_symbol_candidates(&pool)
            ))
        }
        n => Err(format!(
            "Error editing {rel_path} [symbol_ambiguous]: symbol {query:?} is ambiguous ({n} matches) in {rel_path}:\n{}\nPass a qualified symbol name (e.g. `Struct::method`) or narrow with `start_line`/`end_line`.",
            format_symbol_candidates(&matches)
        )),
    }
}

fn replace_symbol_span(
    source: &str,
    sym: &super::ast_parser::SymbolNode,
    replacement: &str,
) -> Result<String, String> {
    if sym.start_byte > sym.end_byte
        || sym.end_byte > source.len()
        || !source.is_char_boundary(sym.start_byte)
        || !source.is_char_boundary(sym.end_byte)
    {
        return Err(format!(
            "AST symbol span {}..{} is out of bounds for file length {}",
            sym.start_byte,
            sym.end_byte,
            source.len()
        ));
    }

    let line_start = source[..sym.start_byte].rfind('\n').map_or(0, |nl| nl + 1);
    let after = &source[sym.end_byte..];
    let next_nl = after.find('\n');
    let tail_on_line = match next_nl {
        Some(idx) => after[..idx].strip_suffix('\r').unwrap_or(&after[..idx]),
        None => after,
    };
    let line_end_with_nl = match next_nl {
        Some(idx) => sym.end_byte + idx + 1,
        None => source.len(),
    };
    let prefix_ws_only = source[line_start..sym.start_byte]
        .bytes()
        .all(|b| b == b' ' || b == b'\t');
    let suffix_ws_only = tail_on_line.bytes().all(|b| b == b' ' || b == b'\t');

    let uses_crlf = source.contains("\r\n");
    let rep_lf = replacement.replace("\r\n", "\n");

    let (splice_lo, splice_hi, body) = if prefix_ws_only && suffix_ws_only {
        if rep_lf.is_empty() {
            (line_start, line_end_with_nl, String::new())
        } else {
            let trimmed_eol = if next_nl.is_some() {
                rep_lf.strip_suffix('\n').unwrap_or(&rep_lf)
            } else {
                rep_lf.as_str()
            };
            let base_indent = &source[line_start..sym.start_byte];
            let first_non_empty = trimmed_eol.split('\n').find(|l| !l.trim().is_empty());
            let indented = if !base_indent.is_empty()
                && first_non_empty.is_some_and(|l| !l.starts_with(base_indent))
            {
                trimmed_eol
                    .split('\n')
                    .map(|line| {
                        if line.trim().is_empty() {
                            line.to_owned()
                        } else {
                            format!("{base_indent}{line}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                trimmed_eol.to_owned()
            };
            let final_body = if uses_crlf {
                indented.replace('\n', "\r\n")
            } else {
                indented
            };
            (line_start, sym.end_byte, final_body)
        }
    } else {
        let final_body = if uses_crlf {
            rep_lf.replace('\n', "\r\n")
        } else {
            rep_lf
        };
        (sym.start_byte, sym.end_byte, final_body)
    };

    let mut out = String::with_capacity(splice_lo + body.len() + (source.len() - splice_hi));
    out.push_str(&source[..splice_lo]);
    out.push_str(&body);
    out.push_str(&source[splice_hi..]);
    Ok(out)
}

pub(super) struct AppliedEdit {
    pub(super) new_content: String,
    pub(super) replacements: usize,
}

/// Apply one parsed edit (exact/drift-tolerant, optional `start_line`/`end_line`
/// scope, or fail-closed AST `symbol` target) to an in-memory file buffer.
/// Shared by `fs_ops::edit_local_files` and `managed_file_write::Binding::run`.
pub(super) fn apply_parsed_edit(source: &str, edit: &ParsedEdit) -> Result<AppliedEdit, String> {
    let explicit_scope = match (edit.start_line, edit.end_line) {
        (None, None) => None,
        (s, e) => {
            let total_lines = source.lines().count();
            let lo = s.unwrap_or(1);
            if total_lines == 0 || lo > total_lines {
                return Err(format!(
                    "Error editing {} [invalid-edit]: start_line ({lo}) exceeds file length ({total_lines} lines).",
                    edit.rel_path
                ));
            }
            let hi = e.unwrap_or(total_lines).min(total_lines);
            Some((lo, hi))
        }
    };

    if let Some(symbol_query) = &edit.symbol {
        let Some(parsed) =
            super::ast_parser::parse_file_for_path(Path::new(&edit.rel_path), source)
        else {
            return Err(format!(
                "Error editing {} [symbol_unsupported]: AST symbol targeting is not supported for '{}' (unsupported language extension). Use `target` with optional `start_line`/`end_line` instead.",
                edit.rel_path, edit.rel_path
            ));
        };
        let sym = resolve_ast_symbol(&parsed, &edit.rel_path, symbol_query, explicit_scope)?;
        if !edit.has_target {
            let new_content = replace_symbol_span(source, sym, &edit.edit.replacement)
                .map_err(|err| format!("Error editing {}: {err}", edit.rel_path))?;
            return Ok(AppliedEdit {
                new_content,
                replacements: 1,
            });
        }
        // Both `symbol` AND `target` supplied: scope `target` diff strictly to the symbol's lines.
        let outcome = tofu_project::edit_text::edit_buffer_in_line_range(
            source,
            &edit.rel_path,
            &edit.edit.target,
            &edit.edit.replacement,
            edit.edit.replace_all,
            Some(sym.start_line),
            Some(sym.end_line),
        );
        return finalize_diff_outcome(source, edit, outcome, Some((sym.start_line, sym.end_line)));
    }

    let outcome = tofu_project::edit_text::edit_buffer_in_line_range(
        source,
        &edit.rel_path,
        &edit.edit.target,
        &edit.edit.replacement,
        edit.edit.replace_all,
        edit.start_line,
        edit.end_line,
    );
    finalize_diff_outcome(source, edit, outcome, explicit_scope)
}

fn finalize_diff_outcome(
    source: &str,
    edit: &ParsedEdit,
    mut outcome: Value,
    scope: Option<(usize, usize)>,
) -> Result<AppliedEdit, String> {
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        let err_msg = outcome
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("edit target not found");
        let err_kind = outcome
            .get("errorKind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if matches!(err_kind, Some("match-not-found" | "match_not_found")) {
            return Err(format_edit_not_found_error(
                &edit.rel_path,
                source,
                &edit.edit.target,
                scope,
            ));
        }
        let detail = match err_kind {
            Some(kind) => format!("Error editing {} [{kind}]: {err_msg}", edit.rel_path),
            None => format!("Error editing {}: {err_msg}", edit.rel_path),
        };
        return Err(detail);
    }
    let next = match outcome["new_content"].take() {
        Value::String(text) => text,
        _ => {
            return Err(format!(
                "Error editing {}: missing edited buffer",
                edit.rel_path
            ))
        }
    };
    let count = outcome.get("count").and_then(Value::as_u64).unwrap_or(1) as usize;
    Ok(AppliedEdit {
        new_content: next,
        replacements: count,
    })
}

// Stage independent files under the caller's existing per-path locks. Join
// all writers before the first rename, retaining sorted failures for atomic=false.
fn stage_edits(
    paths: &BTreeSet<PathBuf>,
    buffers: &HashMap<PathBuf, String>,
) -> Vec<io::Result<StagedWrite>> {
    thread::scope(|scope| {
        let mut workers = Vec::with_capacity(paths.len());
        for path in paths.iter().skip(1) {
            let stage = || stage_write(path, buffers[path].as_bytes(), None);
            workers.push(thread::Builder::new().spawn_scoped(scope, stage).ok());
        }
        std::iter::once(None)
            .chain(workers)
            .zip(paths)
            .map(|(worker, path)| match worker {
                Some(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("edit staging panicked"))),
                None => stage_write(path, buffers[path].as_bytes(), None),
            })
            .collect()
    })
}

fn publish_edits(
    paths: &BTreeSet<PathBuf>,
    pending: Vec<io::Result<StagedWrite>>,
    published: &mut Vec<PathBuf>,
) -> Result<(), (PathBuf, io::Error)> {
    let mut parents = BTreeSet::new();
    let result = paths.iter().zip(pending).try_for_each(|(path, stage)| {
        stage
            .and_then(|file| file.publish(path))
            .map_err(|err| (path.clone(), err))?;
        parents.insert(write_parent(path));
        published.push(path.clone());
        Ok(())
    });
    // Also fence the successful prefix on a later failure, before rollback.
    for parent in parents {
        sync_parent(parent);
    }
    result
}

/// Apply single- or multi-file edits under sorted per-path mutexes using the
/// 6-rung drift-tolerant matching ladder (`tofu_project::edit_text::compute_diff`),
/// optional `start_line`/`end_line` scoping, fail-closed AST `symbol` targeting,
/// atomic rollback on partial multi-file write failure, shifted-line post-edit
/// hunk receipts, and post-edit JSON checks.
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
        let Some(current) = buffers.get_mut(path) else {
            return (
                format!("Error editing {}: internal buffer missing", edit.rel_path),
                true,
            );
        };
        let applied = match apply_parsed_edit(current, edit) {
            Ok(applied) => applied,
            Err(detail) => return (detail, true),
        };
        *current = applied.new_content;
        total_replacements += applied.replacements;
    }

    // Atomically publish each modified file in deterministic sorted path order.
    // On partial IO failure when `atomic=true`, roll back previously written files.
    let ordered_paths: BTreeSet<PathBuf> = buffers.keys().cloned().collect();
    let mut published: Vec<PathBuf> = Vec::with_capacity(ordered_paths.len());
    let result = if let Some(path) = ordered_paths.first().filter(|_| ordered_paths.len() == 1) {
        atomic_write_file(path, buffers[path].as_bytes()).map_err(|err| (path.clone(), err))
    } else {
        publish_edits(
            &ordered_paths,
            stage_edits(&ordered_paths, &buffers),
            &mut published,
        )
    };
    if let Err((path, err)) = result {
        let rel = workspace_relative_display(workspace, &path);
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
    let mut hunk_receipts: Vec<String> = Vec::new();
    let mut post_notes: Vec<String> = Vec::new();
    for path in &ordered_paths {
        let updated = &buffers[path];
        let rel = workspace_relative_display(workspace, path);
        if let Some(orig) = originals.get(path) {
            let snippet =
                tofu_project::edit_text::format_post_edit_hunk_receipt(&rel, orig, updated);
            if !snippet.is_empty() {
                hunk_receipts.push(snippet);
            }
        }
        if let Some(note) =
            post_edit_json_note(&rel, originals.get(path).map(String::as_str), updated)
        {
            post_notes.push(note);
        }
    }

    let summary_target = match (ordered_paths.len(), ordered_paths.iter().next()) {
        (1, Some(only_path)) => workspace_relative_display(workspace, only_path),
        (n, _) => format!("{n} files"),
    };
    let mut receipt = format!("applied {total_replacements} replacement(s) to {summary_target}");
    if !hunk_receipts.is_empty() {
        receipt.push('\n');
        receipt.push_str(&hunk_receipts.join("\n"));
    }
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

fn is_ident_byte(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn line_matches_header_token_bounded(line: &str, header: &str) -> bool {
    let lt = line.trim();
    let ht = header.trim();
    if ht.is_empty() {
        return false;
    }
    let starts_ident = ht.chars().next().is_some_and(is_ident_byte);
    let ends_ident = ht.chars().last().is_some_and(is_ident_byte);
    let mut search_from = 0usize;
    while let Some(rel) = lt[search_from..].find(ht) {
        let start = search_from + rel;
        let end = start + ht.len();
        let left_ok = !starts_ident || lt[..start].chars().last().is_none_or(|c| !is_ident_byte(c));
        let right_ok = !ends_ident || lt[end..].chars().next().is_none_or(|c| !is_ident_byte(c));
        if left_ok && right_ok {
            return true;
        }
        if let Some(ch) = lt[start..].chars().next() {
            search_from = start + ch.len_utf8();
        } else {
            break;
        }
    }
    false
}

/// For non-AST config/markdown files (e.g. `[section]` or `## Heading`), bound
/// a header's scope at the next column-0 sibling header line when one exists.
fn infer_non_ast_section_end(file_lines: &[String], anchor: usize, win_hi: usize) -> usize {
    let hdr = file_lines.get(anchor).map(String::as_str).unwrap_or("");
    let is_ini_section = hdr.starts_with('[') && hdr.trim_end().ends_with(']');
    let md_hashes = hdr.bytes().take_while(|&b| b == b'#').count();
    let is_md_heading = md_hashes > 0 && hdr.as_bytes().get(md_hashes) == Some(&b' ');
    if !is_ini_section && !is_md_heading {
        return win_hi;
    }
    for (offset, line) in file_lines[(anchor + 1)..win_hi].iter().enumerate() {
        let idx = anchor + 1 + offset;
        if is_ini_section && line.starts_with('[') && line.trim_end().ends_with(']') {
            return idx;
        }
        if is_md_heading {
            let h = line.bytes().take_while(|&b| b == b'#').count();
            if h > 0 && h <= md_hashes && line.as_bytes().get(h) == Some(&b' ') {
                return idx;
            }
        }
    }
    win_hi
}

/// Resolve one or more stacked semantic `@@ <header>` lines into 0-based
/// `[lo..hi]` scope windows inside `file_lines`, using AST symbol spans when
/// available and exact/token-bounded header matching otherwise.
fn resolve_patch_context_scopes(
    file_lines: &[String],
    rel_path: &str,
    headers: &[String],
    search_cursor: usize,
    parsed_ast: &mut Option<Option<super::ast_parser::ParsedFile>>,
) -> Result<Vec<(usize, usize)>, String> {
    if headers.is_empty() {
        return Ok(vec![(0, file_lines.len())]);
    }
    if parsed_ast.is_none() {
        let joined = file_lines.join("\n");
        *parsed_ast = Some(super::ast_parser::parse_file_for_path(
            Path::new(rel_path),
            &joined,
        ));
    }
    let ast_opt = parsed_ast.as_ref().and_then(|o| o.as_ref());

    let mut windows: Vec<(usize, usize)> = vec![(0, file_lines.len())];
    for (h_idx, header) in headers.iter().enumerate() {
        let h_trim = header.trim();
        let mut next_windows: Vec<(usize, usize)> = Vec::new();
        // Prefer searching at/after `search_cursor` on the first header for
        // sequential V4A hunks, falling back to full window if unmatched.
        let search_passes: &[bool] =
            if h_idx == 0 && search_cursor > 0 && search_cursor < file_lines.len() {
                &[true, false]
            } else {
                &[false]
            };

        for &respect_cursor in search_passes {
            next_windows.clear();
            for &(win_lo, win_hi) in &windows {
                let scan_lo = if respect_cursor {
                    win_lo.max(search_cursor)
                } else {
                    win_lo
                };
                if scan_lo >= win_hi {
                    continue;
                }
                // 1. Exact trimmed line matches first, then token-bounded containment.
                let mut matched_lines: Vec<usize> = (scan_lo..win_hi)
                    .filter(|&idx| file_lines[idx].trim() == h_trim)
                    .collect();
                if matched_lines.is_empty() {
                    matched_lines = (scan_lo..win_hi)
                        .filter(|&idx| line_matches_header_token_bounded(&file_lines[idx], h_trim))
                        .collect();
                }

                if !matched_lines.is_empty() {
                    for line_idx in matched_lines {
                        let line_1 = line_idx + 1;
                        let ast_span = ast_opt.and_then(|parsed| {
                            parsed
                                .symbols
                                .iter()
                                .filter(|s| s.start_line == line_1 || s.name_line == line_1)
                                .max_by_key(|s| s.end_line.saturating_sub(s.start_line))
                                .map(|s| {
                                    (
                                        s.start_line.saturating_sub(1).max(win_lo),
                                        s.end_line.min(win_hi),
                                    )
                                })
                        });
                        let span = ast_span.unwrap_or_else(|| {
                            (
                                line_idx,
                                infer_non_ast_section_end(file_lines, line_idx, win_hi),
                            )
                        });
                        if !next_windows.contains(&span) {
                            next_windows.push(span);
                        }
                    }
                } else if let Some(parsed) = ast_opt {
                    // 2. Semantic AST symbol header fallback (e.g. `@@ Engine::run`).
                    let (syms, _) =
                        match_ast_symbol_candidates(parsed, h_trim, Some((scan_lo + 1, win_hi)));
                    for sym in syms {
                        let span = (
                            sym.start_line.saturating_sub(1).max(win_lo),
                            sym.end_line.min(win_hi),
                        );
                        if !next_windows.contains(&span) {
                            next_windows.push(span);
                        }
                    }
                }
            }
            if !next_windows.is_empty() {
                break;
            }
        }

        if next_windows.is_empty() {
            return Err(header.clone());
        }
        windows = next_windows;
    }
    Ok(windows)
}

/// Find candidate `(start_idx, replacement_lines)` matches for a patch hunk inside
/// scoped `[lo..hi]` windows using a 3-rung precision ladder:
/// 1) exact lines, 2) trailing-whitespace trimmed, 3) uniform indent offset.
fn find_hunk_candidates_in_scopes(
    file_lines: &[String],
    old_lines: &[String],
    new_lines: &[String],
    scopes: &[(usize, usize)],
    is_eof: bool,
) -> Vec<(usize, Vec<String>)> {
    let old_len = old_lines.len();
    if old_len == 0 || file_lines.len() < old_len {
        return Vec::new();
    }
    let eof_pos = file_lines.len() - old_len;

    let collect_positions = |scopes: &[(usize, usize)]| -> Vec<usize> {
        let mut seen = BTreeSet::new();
        for &(lo, hi) in scopes {
            let capped_hi = hi.min(file_lines.len());
            if capped_hi < lo + old_len {
                continue;
            }
            let max_s = capped_hi - old_len;
            if is_eof {
                if eof_pos >= lo && eof_pos <= max_s {
                    seen.insert(eof_pos);
                }
            } else {
                for idx in lo..=max_s {
                    seen.insert(idx);
                }
            }
        }
        seen.into_iter().collect()
    };

    let positions = collect_positions(scopes);

    // Rung 1: exact line match.
    let exact: Vec<(usize, Vec<String>)> = positions
        .iter()
        .copied()
        .filter(|&idx| file_lines[idx..idx + old_len] == old_lines[..])
        .map(|idx| (idx, new_lines.to_vec()))
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    // Rung 2: trailing-whitespace trimmed match.
    let trim_end: Vec<(usize, Vec<String>)> = positions
        .iter()
        .copied()
        .filter(|&idx| {
            file_lines[idx..idx + old_len]
                .iter()
                .zip(old_lines.iter())
                .all(|(a, b)| a.trim_end() == b.trim_end())
        })
        .map(|idx| (idx, new_lines.to_vec()))
        .collect();
    if !trim_end.is_empty() {
        return trim_end;
    }

    // Rung 3: uniform indent offset match (reindenting `new_lines` cleanly).
    let mut indented: Vec<(usize, Vec<String>)> = Vec::new();
    for &idx in &positions {
        let window = &file_lines[idx..idx + old_len];
        if let Some((removed, added)) =
            tofu_project::edit_text::uniform_indent_offset(old_lines, window, false)
        {
            if !removed.is_empty()
                && new_lines
                    .iter()
                    .any(|l| !l.trim().is_empty() && !l.starts_with(removed.as_str()))
            {
                continue;
            }
            let rep = tofu_project::edit_text::reindent_block(new_lines, &removed, &added);
            indented.push((idx, rep));
        }
    }
    indented
}

/// Execute `apply_patch`: applies BOTH standard unified diffs (`--- a/...` /
/// `+++ b/...` with `@@ -l,c +l,c @@` hunks) AND OpenAI/Codex V4A patches
/// (`*** Begin Patch` / `*** Update File:` / `*** Add File:` / `*** Delete File:` /
/// `*** Move to:` / semantic `@@ <header>` / `*** End of File` / `*** End Patch`)
/// strictly inside `workspace` with line/semantic-header disambiguation,
/// drift-tolerant fallback, closest-anchor recovery hints on hunk mismatch,
/// shifted-line post-edit hunk receipts, and atomic multi-file rollback under
/// `FileEditMutex`.
pub fn tool_apply_patch(workspace: &Path, mutex: &FileEditMutex, args: &Value) -> (String, bool) {
    let (output, is_error, _) = tool_apply_patch_with_paths(workspace, mutex, args);
    (output, is_error)
}

pub(super) fn tool_apply_patch_with_paths(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
) -> (String, bool, Vec<(String, PathBuf)>) {
    use tofu_project::edit_text::{FilePatchAction, PatchFormat};

    let Some(patch_text) = args
        .get("patch")
        .or_else(|| args.get("diff"))
        .and_then(Value::as_str)
    else {
        return ("Error: apply_patch requires patch".into(), true, Vec::new());
    };
    let parsed_patch = match tofu_project::edit_text::parse_patch(patch_text) {
        Ok(p) => p,
        Err(err) => return (format!("Error: {err}"), true, Vec::new()),
    };

    // Resolve and confine EVERY source and Move-to destination path before locking.
    struct ResolvedFileOp {
        src_target: PathBuf,
        move_dest: Option<(String, PathBuf)>,
    }
    let mut resolved_ops: Vec<ResolvedFileOp> = Vec::with_capacity(parsed_patch.files.len());
    let mut lock_paths: Vec<PathBuf> = Vec::with_capacity(parsed_patch.files.len());
    for fp in &parsed_patch.files {
        let src_target = match resolve_confined_path(workspace, &fp.rel_path) {
            Ok(p) => p,
            Err(err) => {
                return (
                    format!("Error applying patch to {}: {err}", fp.rel_path),
                    true,
                    Vec::new(),
                );
            }
        };
        lock_paths.push(src_target.clone());
        let move_dest = if let FilePatchAction::Update {
            move_to: Some(dest_rel),
        } = &fp.action
        {
            match resolve_confined_path(workspace, dest_rel) {
                Ok(dest_target) => {
                    lock_paths.push(dest_target.clone());
                    Some((dest_rel.clone(), dest_target))
                }
                Err(err) => {
                    return (
                        format!("Error applying patch to {dest_rel}: {err}"),
                        true,
                        Vec::new(),
                    );
                }
            }
        } else {
            None
        };
        resolved_ops.push(ResolvedFileOp {
            src_target,
            move_dest,
        });
    }

    let _guard = mutex.lock_paths(&lock_paths);

    // Snapshot immutable preimages for EVERY touched path (including Move-to destinations)
    // and seed mutable in-memory `working` buffers.
    let mut preimages: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
    let mut working: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
    let mut snapshot_path = |rel_hint: &str, path: &PathBuf| -> Result<(), String> {
        if preimages.contains_key(path) {
            return Ok(());
        }
        let snap = if path.exists() {
            if path.is_dir() {
                return Err(format!(
                    "Error reading {rel_hint} for apply_patch: path is a directory"
                ));
            }
            match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(err) => {
                    return Err(format!("Error reading {rel_hint} for apply_patch: {err}"));
                }
            }
        } else {
            None
        };
        preimages.insert(path.clone(), snap.clone());
        working.insert(path.clone(), snap);
        Ok(())
    };

    for (fp, op) in parsed_patch.files.iter().zip(resolved_ops.iter()) {
        if let Err(err) = snapshot_path(&fp.rel_path, &op.src_target) {
            return (err, true, Vec::new());
        }
        if let Some((dest_rel, dest_target)) = &op.move_dest {
            if let Err(err) = snapshot_path(dest_rel, dest_target) {
                return (err, true, Vec::new());
            }
        }
    }

    enum FileOutcome {
        Created {
            rel: String,
            target: PathBuf,
        },
        Updated {
            rel: String,
            target: PathBuf,
        },
        Deleted {
            rel: String,
            target: PathBuf,
        },
        Moved {
            old_rel: String,
            new_rel: String,
            old_target: PathBuf,
            new_target: PathBuf,
            before_text: String,
        },
    }

    let mut outcomes: Vec<FileOutcome> = Vec::with_capacity(parsed_patch.files.len());
    let mut file_ops_to_publish: Vec<(String, PathBuf, Option<Vec<u8>>)> = Vec::new();

    for (fp, op) in parsed_patch.files.iter().zip(resolved_ops.iter()) {
        let target = &op.src_target;
        match &fp.action {
            FilePatchAction::Delete => {
                if parsed_patch.format == PatchFormat::CodexV4a
                    && working.get(target).and_then(|o| o.as_ref()).is_none()
                {
                    return (
                        format!(
                            "Error deleting {} during apply_patch: file does not exist",
                            fp.rel_path
                        ),
                        true,
                        Vec::new(),
                    );
                }
                working.insert(target.clone(), None);
                file_ops_to_publish.push((fp.rel_path.clone(), target.clone(), None));
                outcomes.push(FileOutcome::Deleted {
                    rel: fp.rel_path.clone(),
                    target: target.clone(),
                });
            }
            FilePatchAction::Add => {
                let existing = working.get(target).and_then(|o| o.as_ref());
                if parsed_patch.format == PatchFormat::CodexV4a && existing.is_some() {
                    return (
                        format!(
                            "Error applying patch to {}: file already exists (use *** Update File: to modify)",
                            fp.rel_path
                        ),
                        true,
                        Vec::new(),
                    );
                }
                let mut file_lines: Vec<String> = Vec::new();
                if let Some(bytes) = existing {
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
                    let Ok(raw) = String::from_utf8(bytes.clone()) else {
                        return (
                            format!(
                                "Error applying patch to {}: file is not valid UTF-8",
                                fp.rel_path
                            ),
                            true,
                            Vec::new(),
                        );
                    };
                    let norm = raw.replace("\r\n", "\n");
                    let body = norm.strip_suffix('\n').unwrap_or(&norm);
                    if !(body.is_empty() && norm.is_empty()) {
                        file_lines = body.split('\n').map(str::to_owned).collect();
                    }
                }
                for hunk in &fp.hunks {
                    file_lines.extend(hunk.new_lines.iter().cloned());
                }
                let mut rebuilt = file_lines.join("\n");
                if !rebuilt.is_empty() && !rebuilt.ends_with('\n') {
                    rebuilt.push('\n');
                }
                let bytes = rebuilt.into_bytes();
                working.insert(target.clone(), Some(bytes.clone()));
                file_ops_to_publish.push((fp.rel_path.clone(), target.clone(), Some(bytes)));
                outcomes.push(FileOutcome::Created {
                    rel: fp.rel_path.clone(),
                    target: target.clone(),
                });
            }
            FilePatchAction::Update { .. } => {
                let Some(bytes) = working.get(target).and_then(|o| o.as_ref()) else {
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
                let raw_current = match String::from_utf8(bytes.clone()) {
                    Ok(s) => s,
                    Err(_) => {
                        return (
                            format!(
                                "Error applying patch to {}: file is not valid UTF-8",
                                fp.rel_path
                            ),
                            true,
                            Vec::new(),
                        );
                    }
                };
                let before_snapshot_str = raw_current.clone();
                let uses_crlf = raw_current.contains("\r\n");
                let norm_current = if uses_crlf {
                    raw_current.replace("\r\n", "\n")
                } else {
                    raw_current
                };
                let trailing_newline = norm_current.ends_with('\n');
                let body_without_trail = norm_current.strip_suffix('\n').unwrap_or(&norm_current);
                let mut file_lines: Vec<String> =
                    if body_without_trail.is_empty() && norm_current.is_empty() {
                        Vec::new()
                    } else {
                        body_without_trail.split('\n').map(str::to_owned).collect()
                    };

                let mut line_offset: isize = 0;
                let mut search_cursor: usize = 0;
                let mut parsed_ast: Option<Option<super::ast_parser::ParsedFile>> = None;

                for (h_idx, hunk) in fp.hunks.iter().enumerate() {
                    let old_len = hunk.old_lines.len();
                    let new_len = hunk.new_lines.len();
                    let scopes = match resolve_patch_context_scopes(
                        &file_lines,
                        &fp.rel_path,
                        &hunk.context_headers,
                        search_cursor,
                        &mut parsed_ast,
                    ) {
                        Ok(s) => s,
                        Err(missing_header) => {
                            let joined = file_lines.join("\n");
                            let hint_target = if hunk.old_lines.is_empty() {
                                missing_header.clone()
                            } else {
                                hunk.old_lines.join("\n")
                            };
                            return (
                                format_patch_hunk_not_found_error(
                                    &fp.rel_path,
                                    h_idx + 1,
                                    &joined,
                                    &hint_target,
                                    &format!("semantic header '@@ {missing_header}' not found"),
                                ),
                                true,
                                Vec::new(),
                            );
                        }
                    };

                    if old_len == 0 {
                        let insert_at = if !hunk.context_headers.is_empty() {
                            if scopes.len() != 1 {
                                let lines_list: Vec<String> =
                                    scopes.iter().map(|(lo, _)| (lo + 1).to_string()).collect();
                                return (
                                    format!(
                                        "Error applying patch to {}: hunk {} semantic header is ambiguous (matches {} locations at lines {})",
                                        fp.rel_path,
                                        h_idx + 1,
                                        scopes.len(),
                                        lines_list.join(", ")
                                    ),
                                    true,
                                    Vec::new(),
                                );
                            }
                            (scopes[0].0 + 1).min(file_lines.len())
                        } else if hunk.is_eof {
                            file_lines.len()
                        } else {
                            match hunk.old_start {
                                Some(start) if !file_lines.is_empty() => ((start as isize - 1)
                                    + line_offset)
                                    .clamp(0, file_lines.len() as isize)
                                    as usize,
                                _ => file_lines.len(),
                            }
                        };
                        file_lines.splice(insert_at..insert_at, hunk.new_lines.iter().cloned());
                        line_offset += new_len as isize;
                        search_cursor = insert_at + new_len;
                        parsed_ast = None;
                        continue;
                    }

                    let candidates = find_hunk_candidates_in_scopes(
                        &file_lines,
                        &hunk.old_lines,
                        &hunk.new_lines,
                        &scopes,
                        hunk.is_eof,
                    );

                    if candidates.len() == 1 {
                        let (pos, rep_lines) =
                            candidates.into_iter().next().unwrap_or((0, Vec::new()));
                        let rep_len = rep_lines.len();
                        file_lines.splice(pos..pos + old_len, rep_lines);
                        line_offset += rep_len as isize - old_len as isize;
                        search_cursor = pos + rep_len;
                        parsed_ast = None;
                        continue;
                    }

                    if candidates.len() > 1 {
                        let starts: Vec<usize> = candidates.iter().map(|(p, _)| *p).collect();
                        let Some(old_start) = hunk.old_start else {
                            let lines_list: Vec<String> =
                                starts.iter().map(|i| (i + 1).to_string()).collect();
                            return (
                                format!(
                                    "Error applying patch to {}: hunk {} is ambiguous (matches {} locations at lines {}); include a `@@ -<line>,... @@` / semantic `@@ <header>` anchor or more surrounding context",
                                    fp.rel_path,
                                    h_idx + 1,
                                    starts.len(),
                                    lines_list.join(", ")
                                ),
                                true,
                                Vec::new(),
                            );
                        };
                        let expected = (old_start as isize - 1) + line_offset;
                        match pick_closest_hunk_start(&starts, expected) {
                            Ok(pos) => {
                                let rep_lines = candidates
                                    .into_iter()
                                    .find_map(|(p, r)| (p == pos).then_some(r))
                                    .unwrap_or_else(|| hunk.new_lines.clone());
                                let rep_len = rep_lines.len();
                                file_lines.splice(pos..pos + old_len, rep_lines);
                                line_offset += rep_len as isize - old_len as isize;
                                search_cursor = pos + rep_len;
                                parsed_ast = None;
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

                    // Final drift-tolerant fallback via `compute_diff` (handles
                    // unicode-escape / smart-punctuation drift within resolved scope).
                    let old_block = hunk.old_lines.join("\n");
                    let new_block = hunk.new_lines.join("\n");
                    let joined = file_lines.join("\n");
                    let mut applied_via_fallback = false;
                    if !hunk.is_eof && scopes.len() == 1 {
                        let (lo, hi) = scopes[0];
                        let (scope_start, scope_end) = if lo == 0 && hi == file_lines.len() {
                            (None, None)
                        } else {
                            (Some(lo + 1), Some(hi.max(lo + 1)))
                        };
                        let outcome = tofu_project::edit_text::edit_buffer_in_line_range(
                            &joined,
                            &fp.rel_path,
                            &old_block,
                            &new_block,
                            false,
                            scope_start,
                            scope_end,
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
                            parsed_ast = None;
                            applied_via_fallback = true;
                        } else if matches!(
                            outcome.get("errorKind").and_then(Value::as_str),
                            Some("ambiguous-match" | "ambiguous_match")
                        ) {
                            let detail = outcome
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("hunk is ambiguous");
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
                    }
                    if applied_via_fallback {
                        continue;
                    }

                    let reason = if hunk.is_eof {
                        "hunk marked '*** End of File' did not match end of file"
                    } else if !hunk.context_headers.is_empty() {
                        "hunk did not match within semantic @@ scope"
                    } else {
                        "hunk did not match file contents"
                    };
                    return (
                        format_patch_hunk_not_found_error(
                            &fp.rel_path,
                            h_idx + 1,
                            &joined,
                            &old_block,
                            reason,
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
                let rebuilt_bytes = rebuilt.into_bytes();

                if let Some((dest_rel, dest_target)) = &op.move_dest {
                    if dest_target != target {
                        working.insert(target.clone(), None);
                        working.insert(dest_target.clone(), Some(rebuilt_bytes.clone()));
                        // Write destination first, then delete source so rollback always restores both.
                        file_ops_to_publish.push((
                            dest_rel.clone(),
                            dest_target.clone(),
                            Some(rebuilt_bytes),
                        ));
                        file_ops_to_publish.push((fp.rel_path.clone(), target.clone(), None));
                        outcomes.push(FileOutcome::Moved {
                            old_rel: fp.rel_path.clone(),
                            new_rel: dest_rel.clone(),
                            old_target: target.clone(),
                            new_target: dest_target.clone(),
                            before_text: before_snapshot_str,
                        });
                    } else {
                        working.insert(target.clone(), Some(rebuilt_bytes.clone()));
                        file_ops_to_publish.push((
                            fp.rel_path.clone(),
                            target.clone(),
                            Some(rebuilt_bytes),
                        ));
                        outcomes.push(FileOutcome::Updated {
                            rel: fp.rel_path.clone(),
                            target: target.clone(),
                        });
                    }
                } else {
                    working.insert(target.clone(), Some(rebuilt_bytes.clone()));
                    file_ops_to_publish.push((
                        fp.rel_path.clone(),
                        target.clone(),
                        Some(rebuilt_bytes),
                    ));
                    outcomes.push(FileOutcome::Updated {
                        rel: fp.rel_path.clone(),
                        target: target.clone(),
                    });
                }
            }
        }
    }

    // Publish every modified/created/deleted/moved file atomically; on any partial I/O
    // failure, roll back every previously published path to its exact preimage.
    let mut published: Vec<PathBuf> = Vec::with_capacity(file_ops_to_publish.len());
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

    for (rel_hint, target, maybe_bytes) in file_ops_to_publish {
        let rel = workspace_relative_display(workspace, &target);
        match maybe_bytes {
            Some(bytes) => {
                if let Err(err) = atomic_write_file(&target, &bytes) {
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
                    .and_then(|b| std::str::from_utf8(b).ok());
                if let Ok(content_str) = std::str::from_utf8(&bytes) {
                    if let Some(note) = post_edit_json_note(&rel, before_text, content_str) {
                        post_notes.push(note);
                    }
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
        if !published.contains(&target) {
            published.push(target);
        }
    }

    let mut applied_files: Vec<String> = Vec::with_capacity(outcomes.len());
    let mut hunk_receipts: Vec<String> = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        match outcome {
            FileOutcome::Created { rel, target } => {
                let display = workspace_relative_display(workspace, &target);
                let after_str = working
                    .get(&target)
                    .and_then(|o| o.as_deref())
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                let snippet = tofu_project::edit_text::format_created_file_snippet(&rel, after_str);
                if !snippet.is_empty() {
                    hunk_receipts.push(snippet);
                }
                applied_files.push(display);
            }
            FileOutcome::Updated { rel, target } => {
                let display = workspace_relative_display(workspace, &target);
                let before_str = preimages
                    .get(&target)
                    .and_then(|o| o.as_deref())
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                let after_str = working
                    .get(&target)
                    .and_then(|o| o.as_deref())
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                let snippet = tofu_project::edit_text::format_post_edit_hunk_receipt(
                    &rel, before_str, after_str,
                );
                if !snippet.is_empty() {
                    hunk_receipts.push(snippet);
                }
                applied_files.push(display);
            }
            FileOutcome::Deleted { rel, target } => {
                let display = workspace_relative_display(workspace, &target);
                hunk_receipts.push(format!("@@ {rel} (deleted) @@"));
                applied_files.push(display);
            }
            FileOutcome::Moved {
                old_rel,
                new_rel,
                old_target,
                new_target,
                before_text,
            } => {
                let old_display = workspace_relative_display(workspace, &old_target);
                let new_display = workspace_relative_display(workspace, &new_target);
                let after_str = working
                    .get(&new_target)
                    .and_then(|o| o.as_deref())
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                hunk_receipts.push(tofu_project::edit_text::format_moved_file_receipt(
                    &old_rel,
                    &new_rel,
                    &before_text,
                    after_str,
                ));
                applied_files.push(format!("{old_display} -> {new_display}"));
            }
        }
    }

    let mut receipt = format!(
        "applied patch to {} file(s): {}",
        applied_files.len(),
        applied_files.join(", ")
    );
    if !hunk_receipts.is_empty() {
        receipt.push('\n');
        receipt.push_str(&hunk_receipts.join("\n"));
    }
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
        let expected_numbered = concat!(
            "   1\t// sample.rs header documentation line for deterministic deduplication verification\n",
            "   2\tpub fn line2_compute(input: usize) -> usize { input.saturating_mul(2).saturating_add(1) }\n",
            "   3\tpub fn line3_combine(a: usize, b: usize) -> usize { a.saturating_add(b).saturating_mul(3) }\n",
            "   4\tpub fn line4_finish(val: usize) -> String { format!(\"computed-result-value={val}\") }\n",
            "[Showing lines 1-4 of 4]"
        );
        assert_eq!(o1, expected_numbered);

        // 2. Exact unchanged repeat returns concise dedup receipt without internal call_id.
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
                && o2.contains("already in context]")
                && !o2.contains("call-1"),
            "unexpected dedup receipt: {o2}"
        );

        // 3. Ranged read enclosed by live full read also deduplicates cleanly without call_id.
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
                && o3.contains("already in context]")
                && !o3.contains("call-1"),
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
        assert_eq!(o4, expected_numbered);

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

#[cfg(test)]
mod behavioral_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Barrier;

    static FS_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempWorkspace {
        root: PathBuf,
    }

    impl TempWorkspace {
        fn new(label: &str) -> Self {
            let seq = FS_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("tofu-fs-ops-{label}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn path(&self) -> &Path {
            &self.root
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn file_edit_mutex_is_reentrant_deadlock_free_parallel_on_disjoint_paths_and_evicts_idle() {
        let mutex = Arc::new(FileEditMutex::new());
        let a = PathBuf::from("/virtual/a.rs");
        let b = PathBuf::from("/virtual/b.rs");

        // 1. Reentrant on the same thread without deadlocking.
        {
            let _g1 = mutex.lock_paths(&[b.clone(), a.clone()]);
            assert_eq!(mutex.active_entry_count(), 2);
            {
                let _g2 = mutex.lock_paths(std::slice::from_ref(&a));
                assert_eq!(mutex.active_entry_count(), 2);
            }
            assert_eq!(mutex.active_entry_count(), 2);
        }
        assert_eq!(
            mutex.active_entry_count(),
            0,
            "idle mutex table must retain zero entries"
        );

        // 2. Disjoint paths execute concurrently (Barrier proves overlap).
        let barrier = Arc::new(Barrier::new(2));
        let m1 = Arc::clone(&mutex);
        let b1 = Arc::clone(&barrier);
        let p1 = a.clone();
        let t1 = thread::spawn(move || {
            let _g = m1.lock_paths(&[p1]);
            b1.wait();
        });
        let m2 = Arc::clone(&mutex);
        let b2 = Arc::clone(&barrier);
        let p2 = b.clone();
        let t2 = thread::spawn(move || {
            let _g = m2.lock_paths(&[p2]);
            b2.wait();
        });
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(mutex.active_entry_count(), 0);

        // 3. Reversed multi-path orders ([a, b] vs [b, a]) sort identically and never deadlock.
        let start = Arc::new(Barrier::new(2));
        let m1 = Arc::clone(&mutex);
        let s1 = Arc::clone(&start);
        let (a1, b1) = (a.clone(), b.clone());
        let h1 = thread::spawn(move || {
            s1.wait();
            for _ in 0..16 {
                let _g = m1.lock_paths(&[a1.clone(), b1.clone()]);
            }
        });
        let m2 = Arc::clone(&mutex);
        let s2 = Arc::clone(&start);
        let (a2, b2) = (a.clone(), b.clone());
        let h2 = thread::spawn(move || {
            s2.wait();
            for _ in 0..16 {
                let _g = m2.lock_paths(&[b2.clone(), a2.clone()]);
            }
        });
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!(mutex.active_entry_count(), 0);
    }

    #[test]
    fn resolve_confined_path_enforces_workspace_confinement_against_traversal_nul_and_symlinks() {
        let ws = TempWorkspace::new("confine");
        let outside = TempWorkspace::new("outside");
        fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();
        fs::create_dir_all(ws.path().join("sub/nested")).unwrap();
        fs::write(ws.path().join("sub/ok.txt"), "safe").unwrap();

        let canon_ws = fs::canonicalize(ws.path()).unwrap();

        assert_eq!(
            resolve_confined_path(ws.path(), "").unwrap_err(),
            "path must not be empty"
        );
        assert_eq!(
            resolve_confined_path(ws.path(), "sub/a\0b.txt").unwrap_err(),
            "path must not contain NUL bytes"
        );
        let trav = resolve_confined_path(ws.path(), "../secret.txt").unwrap_err();
        assert!(trav.contains("escapes workspace root"), "{trav}");
        let deep_trav = resolve_confined_path(ws.path(), "sub/../../secret.txt").unwrap_err();
        assert!(deep_trav.contains("escapes workspace root"), "{deep_trav}");
        let abs_out = resolve_confined_path(
            ws.path(),
            &outside.path().join("secret.txt").to_string_lossy(),
        )
        .unwrap_err();
        assert!(abs_out.contains("escapes workspace root"), "{abs_out}");

        // Internal `..` stays inside workspace and normalizes cleanly.
        let norm = resolve_confined_path(ws.path(), "sub/nested/../ok.txt").unwrap();
        assert_eq!(norm, canon_ws.join("sub/ok.txt"));
        assert_eq!(workspace_relative_display(ws.path(), &norm), "sub/ok.txt");

        // Absolute path inside workspace is accepted.
        let abs_in =
            resolve_confined_path(ws.path(), &canon_ws.join("sub/ok.txt").to_string_lossy())
                .unwrap();
        assert_eq!(abs_in, canon_ws.join("sub/ok.txt"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Live symlink pointing outside workspace is refused.
            let escape_link = ws.path().join("escape_link");
            symlink(outside.path().join("secret.txt"), &escape_link).unwrap();
            let err = resolve_confined_path(ws.path(), "escape_link").unwrap_err();
            assert!(err.contains("escapes workspace via symlink"), "{err}");

            // Directory symlink pointing outside workspace is refused for nested path.
            let escape_dir = ws.path().join("escape_dir");
            symlink(outside.path(), &escape_dir).unwrap();
            let err = resolve_confined_path(ws.path(), "escape_dir/new_file.txt").unwrap_err();
            assert!(err.contains("escapes workspace via symlink"), "{err}");

            // Dangling symlink pointing outside workspace is refused.
            let dangling_out = ws.path().join("dangling_out");
            symlink(outside.path().join("does_not_exist.txt"), &dangling_out).unwrap();
            let err = resolve_confined_path(ws.path(), "dangling_out").unwrap_err();
            assert!(
                err.contains("escapes workspace via dangling symlink"),
                "{err}"
            );

            // Symlink pointing inside workspace is accepted and stays confined.
            let internal_link = ws.path().join("internal_link");
            symlink(ws.path().join("sub/ok.txt"), &internal_link).unwrap();
            let resolved_in = resolve_confined_path(ws.path(), "internal_link").unwrap();
            assert_eq!(resolved_in, canon_ws.join("sub/ok.txt"));

            // Dangling symlink pointing inside workspace is accepted.
            let dangling_in = ws.path().join("dangling_in");
            symlink(ws.path().join("sub/future.txt"), &dangling_in).unwrap();
            let resolved_dangling_in = resolve_confined_path(ws.path(), "dangling_in").unwrap();
            assert!(resolved_dangling_in.starts_with(&canon_ws));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_confined_path_rejects_chained_dangling_symlinks_and_loops() {
        use std::os::unix::fs::symlink;

        let ws = TempWorkspace::new("chain-confine");
        let outside = TempWorkspace::new("chain-outside");
        let canon_ws = fs::canonicalize(ws.path()).unwrap();
        fs::create_dir_all(ws.path().join("sub")).unwrap();

        // Chained dangling symlink escaping workspace: a -> b -> /outside/x.
        symlink(outside.path().join("x"), ws.path().join("b")).unwrap();
        symlink(ws.path().join("b"), ws.path().join("a")).unwrap();
        let err = resolve_confined_path(ws.path(), "a").unwrap_err();
        assert!(
            err.contains("escapes workspace via dangling symlink"),
            "expected chained dangling escape error, got: {err}"
        );

        // Relative chained dangling symlink traversing through a symlinked parent dir.
        let deep = ws.path().join("deep/inner");
        fs::create_dir_all(&deep).unwrap();
        symlink(&deep, ws.path().join("dir_link")).unwrap();
        symlink("../../../outside-missing", deep.join("hop")).unwrap();
        symlink("dir_link/hop", ws.path().join("via_dir_link")).unwrap();
        assert!(
            resolve_confined_path(ws.path(), "via_dir_link").is_err(),
            "expected relative escape through symlinked parent dir to fail"
        );

        // Dangling symlink whose `..` collapses lexically inside `ws` but escapes after
        // expanding an intermediate directory symlink (`sub/esc_deep -> outside/d1/d2`).
        let outside_deep = outside.path().join("d1/d2");
        fs::create_dir_all(&outside_deep).unwrap();
        symlink(&outside_deep, ws.path().join("sub/esc_deep")).unwrap();
        symlink(
            "sub/esc_deep/../../outside-new",
            ws.path().join("via_esc_dotdot"),
        )
        .unwrap();
        assert!(
            resolve_confined_path(ws.path(), "via_esc_dotdot").is_err(),
            "expected symlink with `..` after symlinked dir to fail closed"
        );

        // Chained dangling symlink staying inside workspace returns canonicalized target, not raw link.
        symlink("sub/new_target.txt", ws.path().join("in_b")).unwrap();
        symlink("in_b", ws.path().join("in_a")).unwrap();
        let resolved = resolve_confined_path(ws.path(), "in_a").unwrap();
        assert_eq!(resolved, canon_ws.join("sub/new_target.txt"));

        // Direct and mutual symlink loops fail closed.
        symlink("self_loop", ws.path().join("self_loop")).unwrap();
        let self_err = resolve_confined_path(ws.path(), "self_loop").unwrap_err();
        assert!(self_err.contains("symlink"), "{self_err}");

        symlink("loop_b", ws.path().join("loop_a")).unwrap();
        symlink("loop_a", ws.path().join("loop_b")).unwrap();
        let loop_err = resolve_confined_path(ws.path(), "loop_a").unwrap_err();
        assert!(loop_err.contains("symlink"), "{loop_err}");

        // Chain exceeding POSIX_SYMLOOP_MAX (40) fails closed.
        for i in 0..=40usize {
            let link = ws.path().join(format!("c_{i}"));
            let target = if i == 40 {
                "sub/end.txt".to_owned()
            } else {
                format!("c_{}", i + 1)
            };
            symlink(target, link).unwrap();
        }
        let deep_err = resolve_confined_path(ws.path(), "c_0").unwrap_err();
        assert!(deep_err.contains("40"), "{deep_err}");
        // 40 hops (c_1 -> ... -> c_40 -> sub/end.txt) succeeds and returns canonical target.
        assert_eq!(
            resolve_confined_path(ws.path(), "c_1").unwrap(),
            canon_ws.join("sub/end.txt")
        );
    }

    #[test]
    fn atomic_write_and_tool_write_preserve_permissions_guard_overwrite_and_append() {
        let ws = TempWorkspace::new("write");
        let mutex = FileEditMutex::new();
        let target = ws.path().join("nested/script.sh");

        atomic_write_file(&target, b"#!/bin/sh\necho v1\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "#!/bin/sh\necho v1\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
            atomic_write_file(&target, b"#!/bin/sh\necho v2\n").unwrap();
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o750, "atomic replacement must preserve mode bits");
        }

        // No stray `.tmp` files remain in parent dir.
        let leftovers: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        // `overwrite: false` refuses existing file and leaves bytes untouched.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_write_file(
            ws.path(),
            &mutex,
            &json!({"path": "nested/script.sh", "content": "clobber", "overwrite": false}),
            |_| panic!("local write must not call registered_mutate"),
        )
        else {
            panic!("expected overwrite refusal");
        };
        assert!(output.contains("overwrite is false"), "{output}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "#!/bin/sh\necho v2\n");

        // `append: true` appends cleanly.
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_write_file(
            ws.path(),
            &mutex,
            &json!({"path": "nested/script.sh", "content": "echo v3\n", "append": true}),
            |_| panic!("local append must not call registered_mutate"),
        )
        else {
            panic!("expected successful append");
        };
        assert!(output.contains("wrote 8 bytes"), "{output}");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "#!/bin/sh\necho v2\necho v3\n"
        );

        // Missing path and escaping path fail cleanly.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_write_file(ws.path(), &mutex, &json!({"content": "x"}), |_| {
            panic!("should not dispatch")
        })
        else {
            panic!("expected missing path error");
        };
        assert_eq!(output, "Error: write_file requires path");

        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_write_file(
            ws.path(),
            &mutex,
            &json!({"path": "../escape.txt", "content": "x"}),
            |_| panic!("should not dispatch"),
        )
        else {
            panic!("expected escape error");
        };
        assert!(output.contains("escapes workspace root"), "{output}");

        // Invalid JSON triggers post-edit check note while still writing atomically.
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_write_file(
            ws.path(),
            &mutex,
            &json!({"path": "broken.json", "content": "{\"a\": }"}),
            |_| panic!("should not dispatch"),
        )
        else {
            panic!("expected write of broken json to report check note");
        };
        assert!(output.contains("wrote 7 bytes to broken.json"), "{output}");
        assert!(
            output.to_ascii_lowercase().contains("json") || output.contains("syntax"),
            "expected post-edit JSON diagnostic note, got: {output}"
        );

        // `tofu://workspace/...` routes to registered_mutate callback.
        let uri = format!("{WORKSPACE_URI_PREFIX}ws-1/src/lib.rs");
        let mut seen_req = None;
        let run = tool_write_file(
            ws.path(),
            &mutex,
            &json!({"path": uri, "content": "fn main() {}", "append": false, "overwrite": false}),
            |req| {
                seen_req = Some(req);
                ToolRun::Finished {
                    output: "delegated".into(),
                    is_error: false,
                }
            },
        );
        assert_eq!(
            run,
            ToolRun::Finished {
                output: "delegated".into(),
                is_error: false
            }
        );
        let req = seen_req.expect("registered_mutate must be invoked");
        assert_eq!(req.uri, format!("{WORKSPACE_URI_PREFIX}ws-1/src/lib.rs"));
        assert!(matches!(
            req.operation,
            FileMutation::Write {
                ref content,
                append: false,
                overwrite: false
            } if content == "fn main() {}"
        ));
    }

    #[test]
    fn read_file_pages_through_log_lines_past_the_prefix_ceiling() {
        let ws = TempWorkspace::new("log-tail");
        let rows = HARD_READ_MAX_BYTES / 100;
        let mut log = format!("{}\n", "x".repeat(99)).repeat(rows);
        log.push_str(&"a".repeat(HARD_READ_MAX_BYTES - log.len() - 1));
        log.push_str("实验完成\r\nfinal score = 0.91");
        fs::write(ws.path().join("experiment.log"), log).unwrap();
        let (out, err) = tool_read_file(
            ws.path(),
            &json!({"path":"experiment.log","start_line":rows+1,"end_line":rows+2}),
        );
        assert!(
            !err && out.contains("实验完成\n") && out.contains("final score = 0.91"),
            "{out}"
        );
        assert!(!out.contains("truncated"), "{out}");
        let (tail, err) = tool_read_file(
            ws.path(),
            &json!({"path":"experiment.log","offset":rows+2,"limit":1}),
        );
        assert!(!err && tail.contains("final score = 0.91"), "{tail}");
        assert!(tail.contains(&format!("of {}]", rows + 2)), "{tail}");
    }

    #[test]
    fn read_file_pages_skip_oversized_lines_without_skipping_any_partial_line() {
        let ws = TempWorkspace::new("huge-line");
        let log = format!("first\n{}\nlast\n", "测".repeat(HARD_READ_MAX_BYTES));
        fs::write(ws.path().join("huge.log"), log).unwrap();
        for cap in [7, 40] {
            let (out, err) = tool_read_file(ws.path(), &json!({"path":"huge.log","max_bytes":cap}));
            assert!(
                !err && out.contains("first") && out.contains("next start_line=2"),
                "{out}"
            );
            assert!(!out.contains("测") && !out.contains('�'));
        }
        let (partial, err) = tool_read_file(
            ws.path(),
            &json!({"path":"huge.log","start_line":2,"max_bytes":7}),
        );
        assert!(
            !err && partial.contains("测测\n") && partial.contains("line 2 incomplete"),
            "{partial}"
        );
        assert!(!partial.contains("next start_line=3") && !partial.contains('�'));
        let (tail, err) =
            tool_read_file(ws.path(), &json!({"path":"huge.log","offset":3,"limit":1}));
        assert!(!err && tail.contains("   3\tlast\n"), "{tail}");
    }

    #[test]
    fn read_file_pages_report_registered_prefix_limits_instead_of_false_eof() {
        let reader = |_: &str, _: usize| {
            Ok(FilePrefix {
                bytes: b"first\npartial".to_vec(),
                total_bytes: 100,
            })
        };
        let (out, err) =
            tool_read_file_with_prefix(&json!({"path":"remote.log","start_line":3}), reader);
        assert!(
            err && out.contains("prefix") && !out.contains("0 lines"),
            "{out}"
        );
        let (out, err) = tool_read_file_with_prefix(
            &json!({"path":"remote.log","start_line":1,"end_line":2}),
            reader,
        );
        assert!(
            !err && out.contains("first") && out.contains("prefix"),
            "{out}"
        );
        assert!(
            !out.contains("of 2") && !out.contains("next start_line=3"),
            "{out}"
        );
    }

    #[test]
    fn read_file_handles_line_slicing_truncation_binary_dirs_batches_and_registered_prefix() {
        let ws = TempWorkspace::new("read");
        fs::create_dir_all(ws.path().join("subdir")).unwrap();
        let lines: Vec<String> = (1..=20).map(|i| format!("line-{i:02}: payload")).collect();
        fs::write(ws.path().join("doc.txt"), lines.join("\n")).unwrap();
        fs::write(ws.path().join("bin.dat"), b"PNG\x00\x01\x02\x03binary").unwrap();

        // Full read.
        let (out, err) = tool_read_file(ws.path(), &json!({"path": "doc.txt"}));
        assert!(!err, "{out}");
        assert!(out.contains("line-01: payload") && out.contains("line-20: payload"));

        // Line slicing (`start_line`..`end_line`).
        let (sliced, err) = tool_read_file(
            ws.path(),
            &json!({"path": "doc.txt", "start_line": 3, "end_line": 5}),
        );
        assert!(!err, "{sliced}");
        assert!(sliced.contains("   3\tline-03: payload\n"));
        assert!(sliced.contains("   5\tline-05: payload\n"));
        assert!(!sliced.contains("line-02") && !sliced.contains("line-06"));

        // `offset` + `limit` and byte-limit truncation.
        let (limited, err) = tool_read_file(
            ws.path(),
            &json!({"path": "doc.txt", "offset": 10, "limit": 5, "max_bytes": 40}),
        );
        assert!(!err, "{limited}");
        assert!(limited.contains("  10\tline-10: payload"));
        assert!(
            limited.contains(
                "[Showing lines 10-10 of 20; truncated at byte limit 40 — next start_line=11]"
            ),
            "{limited}"
        );

        // Out-of-range slice reports 0 lines cleanly.
        let (empty_range, err) = tool_read_file(
            ws.path(),
            &json!({"path": "doc.txt", "start_line": 99, "end_line": 110}),
        );
        assert!(!err, "{empty_range}");
        assert!(
            empty_range.contains("0 lines in requested range; 20 total lines"),
            "{empty_range}"
        );

        // Oversized (>800 lines) full read produces bounded preview marker.
        let big: String = (1..=850).map(|i| format!("row-{i}\n")).collect();
        fs::write(ws.path().join("big.txt"), &big).unwrap();
        let (big_out, err) = tool_read_file(ws.path(), &json!({"path": "big.txt"}));
        assert!(!err, "{big_out}");
        assert!(big_out.contains("row-800"));
        assert!(!big_out.contains("row-801"));
        assert!(
            big_out.contains("[Showing lines 1-800 of 850;")
                && big_out.contains("next start_line=801")
                && big_out.contains("pass start_line/end_line to read more]"),
            "{big_out}"
        );

        // Binary refusal, directory refusal, missing path, empty batch refusals.
        let (bin_err, is_err) = tool_read_file(ws.path(), &json!({"path": "bin.dat"}));
        assert!(
            is_err && bin_err.contains("binary file detected"),
            "{bin_err}"
        );
        let (dir_err, is_err) = tool_read_file(ws.path(), &json!({"path": "subdir"}));
        assert!(
            is_err && dir_err.contains("path is a directory"),
            "{dir_err}"
        );
        let (missing_arg, is_err) = tool_read_file(ws.path(), &json!({}));
        assert!(is_err && missing_arg == "Error: read_file requires path");
        let (empty_reads, is_err) = tool_read_file(ws.path(), &json!({"reads": []}));
        assert!(is_err && empty_reads == "Error: read_files reads array must not be empty");
        let (empty_paths, is_err) = tool_read_file(ws.path(), &json!({"paths": []}));
        assert!(is_err && empty_paths == "Error: read_files paths array must not be empty");

        // Mixed batch `reads` returns valid section plus error entry with `is_error = true`.
        let (batch, is_err) = tool_read_file(
            ws.path(),
            &json!({
                "reads": [
                    {"path": "doc.txt", "start_line": 1, "end_line": 1},
                    {"path": "missing.txt"},
                    {}
                ]
            }),
        );
        assert!(is_err);
        assert!(batch.contains("=== doc.txt ===\n   1\tline-01: payload"));
        assert!(batch.contains("Error reading missing.txt"));
        assert!(batch.contains("Error: reads entry requires a string path"));

        // `ReadRangeKey::format_label` covers every shape.
        assert_eq!(ReadRangeKey::from_args(&json!({})).format_label(), "full");
        assert_eq!(
            ReadRangeKey::from_args(&json!({"start_line": 2, "end_line": 4})).format_label(),
            "L2-L4"
        );
        assert_eq!(
            ReadRangeKey::from_args(&json!({"start_line": 2, "limit": 5})).format_label(),
            "L2+5"
        );
        assert_eq!(
            ReadRangeKey::from_args(&json!({"start_line": 2})).format_label(),
            "L2-"
        );
        assert_eq!(
            ReadRangeKey::from_args(&json!({"end_line": 4})).format_label(),
            "L1-L4"
        );
        assert_eq!(
            ReadRangeKey::from_args(&json!({"limit": 5})).format_label(),
            "L1+5"
        );

        // `tool_read_file_with_prefix` exercises registered-prefix truncation.
        let (prefixed, is_err) = tool_read_file_with_prefix(
            &json!({"path": "remote.txt", "max_bytes": 5}),
            |rel, _cap| {
                assert_eq!(rel, "remote.txt");
                Ok(FilePrefix {
                    bytes: b"hello".to_vec(),
                    total_bytes: 20,
                })
            },
        );
        assert!(!is_err);
        assert!(
            prefixed.contains("hello")
                && prefixed.contains("[Showing lines")
                && prefixed.contains("20 bytes total"),
            "{prefixed}"
        );

        // `collect_read_paths` collects local paths and skips `tofu://` URIs.
        let collected = collect_read_paths(
            ws.path(),
            &json!({"paths": ["doc.txt", format!("{WORKSPACE_URI_PREFIX}ws/a.txt"), "../escape"]}),
        );
        assert_eq!(collected.len(), 1);
        assert!(collected[0].ends_with("doc.txt"));
    }

    #[test]
    fn staged_edits_stay_private_and_discard_unpublished_siblings_on_failure() {
        let ws = tempfile::tempdir().unwrap();
        let paths = ["a", "b", "c"].map(|name| ws.path().join(name));
        for path in &paths {
            fs::write(path, "old").unwrap();
        }
        let buffers = paths
            .iter()
            .map(|p| (p.clone(), "new".to_owned()))
            .collect();
        let ordered = paths.iter().cloned().collect();
        let pending = stage_edits(&ordered, &buffers);
        assert!(pending.iter().all(Result::is_ok));
        for path in &paths {
            assert_eq!(fs::read(path).unwrap(), b"old");
        }
        fs::remove_file(&paths[1]).unwrap();
        fs::create_dir(&paths[1]).unwrap();
        let mut published = Vec::new();
        let (failed, _) = publish_edits(&ordered, pending, &mut published).unwrap_err();
        assert_eq!(failed, paths[1]);
        assert_eq!(published, paths[..1]);
        assert_eq!(fs::read(&paths[0]).unwrap(), b"new");
        assert_eq!(fs::read(&paths[2]).unwrap(), b"old");
        assert_eq!(fs::read_dir(ws.path()).unwrap().count(), 3);
    }

    #[test]
    fn edit_file_and_multi_edit_enforce_exact_ambiguity_binary_validation_and_atomic_rollback() {
        let ws = TempWorkspace::new("edit");
        let mutex = FileEditMutex::new();
        fs::write(ws.path().join("a.txt"), "alpha\nbeta\nalpha\n").unwrap();
        fs::write(ws.path().join("b.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(ws.path().join("bin.dat"), b"abc\x00def").unwrap();
        fs::write(ws.path().join("bad_utf8.txt"), [0xff, 0xfe, 0xfd]).unwrap();

        // 1. Ambiguous target without `replace_all` refuses and preserves file.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({"path": "a.txt", "old_str": "alpha", "new_str": "ALPHA"}),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected ambiguity refusal");
        };
        assert!(
            output.contains("Error editing a.txt"),
            "unexpected ambiguity error: {output}"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("a.txt")).unwrap(),
            "alpha\nbeta\nalpha\n"
        );

        // 2. `replace_all: true` replaces both occurrences and reports count.
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({"path": "a.txt", "old_str": "alpha", "new_str": "ALPHA", "replace_all": true}),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected replace_all success");
        };
        assert!(
            output.contains("applied 2 replacement(s) to a.txt"),
            "{output}"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("a.txt")).unwrap(),
            "ALPHA\nbeta\nALPHA\n"
        );

        // 3. Multi-edit where edit 2 fails validation leaves edit 1 completely untouched.
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "edits": [
                    {"path": "a.txt", "old_str": "beta", "new_str": "BETA"},
                    {"path": "b.txt", "old_str": "NON_EXISTENT", "new_str": "X"}
                ]
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected multi_edit validation refusal");
        };
        assert!(output.contains("Error editing b.txt"), "{output}");
        assert_eq!(
            fs::read_to_string(ws.path().join("a.txt")).unwrap(),
            "ALPHA\nbeta\nALPHA\n",
            "failed later edit must not leave earlier file mutated"
        );

        // 4. Multi-edit real atomic rollback when publishing the second file fails I/O.
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let locked_dir = ws.path().join("z_readonly");
            fs::create_dir_all(&locked_dir).unwrap();
            let locked_file = locked_dir.join("target.txt");
            fs::write(&locked_file, "before_z\n").unwrap();
            // `a.txt` sorts before `z_readonly/target.txt`, so `a.txt` publishes first,
            // then `z_readonly/target.txt` fails temp-file creation and must roll back `a.txt`.
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).unwrap();
            let run = tool_edit_file(
                ws.path(),
                &mutex,
                &json!({
                    "atomic": true,
                    "edits": [
                        {"path": "a.txt", "old_str": "beta", "new_str": "SHOULD_ROLL_BACK"},
                        {"path": "z_readonly/target.txt", "old_str": "before_z", "new_str": "after_z"}
                    ]
                }),
                |_| panic!("local edit"),
            );
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let ToolRun::Finished {
                output,
                is_error: true,
            } = run
            else {
                panic!("expected atomic rollback error");
            };
            assert!(
                output.contains("rolled back 1 previously written file(s)"),
                "{output}"
            );
            assert_eq!(
                fs::read_to_string(ws.path().join("a.txt")).unwrap(),
                "ALPHA\nbeta\nALPHA\n",
                "a.txt must be rolled back to exact preimage"
            );
        }

        // 5. Argument, binary, non-UTF8, and mixed-workspace URI refusals.
        for (args, expected) in [
            (json!({"edits": []}), "edits array must not be empty"),
            (
                json!({"path": "a.txt", "old_str": "", "new_str": "x"}),
                "target must not be empty",
            ),
            (
                json!({"path": "bin.dat", "old_str": "abc", "new_str": "xyz"}),
                "refusing to edit binary file",
            ),
            (
                json!({"path": "bad_utf8.txt", "old_str": "x", "new_str": "y"}),
                "not valid UTF-8",
            ),
            (
                json!({"path": "../outside.txt", "old_str": "x", "new_str": "y"}),
                "escapes workspace root",
            ),
        ] {
            let ToolRun::Finished {
                output,
                is_error: true,
            } = tool_edit_file(ws.path(), &mutex, &args, |_| panic!("local edit"))
            else {
                panic!("expected error for {args}");
            };
            assert!(
                output.contains(expected),
                "expected {expected:?} in {output:?}"
            );
        }

        let mixed = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "edits": [
                    {"path": format!("{WORKSPACE_URI_PREFIX}ws/a.rs"), "old_str": "a", "new_str": "b"},
                    {"path": "a.txt", "old_str": "beta", "new_str": "BETA"}
                ]
            }),
            |_| panic!("mixed workspace edit must refuse before entry"),
        );
        assert_eq!(
            mixed,
            ToolRun::RefusedBeforeEntry {
                reason: "Use one logical workspace file per edit call.".into()
            }
        );

        let edit_paths = collect_edit_paths(
            ws.path(),
            &json!({
                "edits": [
                    {"path": "a.txt", "old_str": "beta", "new_str": "BETA"},
                    {"path": "a.txt", "old_str": "ALPHA", "new_str": "alpha"},
                    {"path": "b.txt", "old_str": "one", "new_str": "ONE"}
                ]
            }),
        );
        assert_eq!(edit_paths.len(), 2);
    }

    #[test]
    fn delete_file_and_move_file_enforce_confinement_directory_and_overwrite_bounds() {
        let ws = TempWorkspace::new("del-mv");
        let mutex = FileEditMutex::new();
        fs::create_dir_all(ws.path().join("dir_keep")).unwrap();
        fs::write(ws.path().join("one.txt"), "first").unwrap();
        fs::write(ws.path().join("two.txt"), "second").unwrap();

        // delete_file refuses missing path, directory, missing file, and escape.
        let (msg, err) = tool_delete_file(ws.path(), &mutex, &json!({}));
        assert!(err && msg == "Error: delete_file requires path");
        let (msg, err) = tool_delete_file(ws.path(), &mutex, &json!({"path": "dir_keep"}));
        assert!(err && msg.contains("refusing to delete directory"), "{msg}");
        let (msg, err) = tool_delete_file(ws.path(), &mutex, &json!({"path": "../escape.txt"}));
        assert!(err && msg.contains("escapes workspace root"), "{msg}");
        let (msg, err) = tool_delete_file(ws.path(), &mutex, &json!({"path": "missing.txt"}));
        assert!(err && msg.contains("Error deleting missing.txt"), "{msg}");

        // delete_file removes regular file cleanly.
        let (msg, err) = tool_delete_file(ws.path(), &mutex, &json!({"path": "one.txt"}));
        assert!(!err && msg == "deleted one.txt", "{msg}");
        assert!(!ws.path().join("one.txt").exists());

        // move_file guards missing args, missing source, escape, and overwrite=false.
        let (msg, err) = tool_move_file(ws.path(), &mutex, &json!({"destination": "x.txt"}));
        assert!(err && msg == "Error: move_file requires source");
        let (msg, err) = tool_move_file(ws.path(), &mutex, &json!({"source": "two.txt"}));
        assert!(err && msg == "Error: move_file requires destination");
        let (msg, err) = tool_move_file(
            ws.path(),
            &mutex,
            &json!({"source": "missing.txt", "destination": "dst.txt"}),
        );
        assert!(err && msg.contains("source does not exist"), "{msg}");
        let (msg, err) = tool_move_file(
            ws.path(),
            &mutex,
            &json!({"source": "two.txt", "destination": "../out.txt"}),
        );
        assert!(err && msg.contains("escapes workspace root"), "{msg}");

        fs::write(ws.path().join("existing.txt"), "keep-me").unwrap();
        let (msg, err) = tool_move_file(
            ws.path(),
            &mutex,
            &json!({"source": "two.txt", "destination": "existing.txt", "overwrite": false}),
        );
        assert!(
            err && msg.contains("destination already exists and overwrite is false"),
            "{msg}"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("two.txt")).unwrap(),
            "second"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("existing.txt")).unwrap(),
            "keep-me"
        );

        // move_file creates nested parent dirs and succeeds; overwrite=true replaces destination.
        let (msg, err) = tool_move_file(
            ws.path(),
            &mutex,
            &json!({"source": "two.txt", "destination": "deep/sub/moved.txt"}),
        );
        assert!(
            !err && msg == "moved two.txt -> deep/sub/moved.txt",
            "{msg}"
        );
        assert!(!ws.path().join("two.txt").exists());
        assert_eq!(
            fs::read_to_string(ws.path().join("deep/sub/moved.txt")).unwrap(),
            "second"
        );

        let (msg, err) = tool_move_file(
            ws.path(),
            &mutex,
            &json!({"source": "deep/sub/moved.txt", "destination": "existing.txt", "overwrite": true}),
        );
        assert!(
            !err && msg == "moved deep/sub/moved.txt -> existing.txt",
            "{msg}"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("existing.txt")).unwrap(),
            "second"
        );
    }

    #[test]
    fn apply_patch_supports_create_modify_crlf_anchor_disambiguation_delete_and_refusals() {
        let ws = TempWorkspace::new("patch");
        let mutex = FileEditMutex::new();
        fs::write(
            ws.path().join("dup.txt"),
            "header\r\nitem\r\nsep1\r\nsep2\r\nsep3\r\nitem\r\nfooter\r\n",
        )
        .unwrap();
        fs::write(ws.path().join("obsolete.txt"), "bye\n").unwrap();

        // Multi-file patch: create `added.txt`, disambiguate second `item` in CRLF `dup.txt` via line anchor, delete `obsolete.txt`.
        let patch = "\
--- /dev/null
+++ b/added.txt
@@ -0,0 +1,2 @@
+created-1
+created-2
--- a/dup.txt
+++ b/dup.txt
@@ -6,1 +6,1 @@
-item
+item-two
--- a/obsolete.txt
+++ /dev/null
@@ -1,1 +0,0 @@
-bye
";
        let (msg, err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": patch}));
        assert!(!err, "{msg}");
        assert!(msg.contains("applied patch to 3 file(s)"), "{msg}");
        assert_eq!(
            fs::read_to_string(ws.path().join("added.txt")).unwrap(),
            "created-1\ncreated-2\n"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("dup.txt")).unwrap(),
            "header\r\nitem\r\nsep1\r\nsep2\r\nsep3\r\nitem-two\r\nfooter\r\n",
            "CRLF line endings and anchored second occurrence must be preserved"
        );
        assert!(!ws.path().join("obsolete.txt").exists());

        // Equidistant ambiguous hunk refuses without mutating earlier files in the same patch.
        fs::write(ws.path().join("tie.txt"), "x\na\nb\nc\nx\n").unwrap();
        let tied_patch = "\
--- a/added.txt
+++ b/added.txt
@@ -1,1 +1,1 @@
-created-1
+SHOULD_NOT_APPLY
--- a/tie.txt
+++ b/tie.txt
@@ -3,1 +3,1 @@
-x
+y
";
        let (msg, err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": tied_patch}));
        assert!(err && msg.contains("ambiguous"), "{msg}");
        assert_eq!(
            fs::read_to_string(ws.path().join("added.txt")).unwrap(),
            "created-1\ncreated-2\n"
        );

        // Missing/empty/malformed/escape/binary patch refusals.
        for (args, needle) in [
            (json!({}), "requires patch"),
            (json!({"patch": "   "}), "must not be empty"),
            (
                json!({"patch": "--- a/x.txt\nnot a plus header\n"}),
                "expected +++ header",
            ),
            (json!({"patch": "no headers here"}), "found no file headers"),
            (
                json!({"patch": "--- /dev/null\n+++ b/../escape.txt\n@@ -0,0 +1,1 @@\n+x\n"}),
                "escapes workspace root",
            ),
        ] {
            let (out, is_err) = tool_apply_patch(ws.path(), &mutex, &args);
            assert!(
                is_err && out.contains(needle),
                "expected {needle:?} in {out:?}"
            );
        }
    }

    #[test]
    fn read_file_detects_png_jpeg_webp_gif_magic_bytes_and_stages_multimodal_images() {
        let ws = TempWorkspace::new("read-vision");

        // 1. Real PNG header (16x12) including oversized >64 KiB payload to verify full re-read.
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&16u32.to_be_bytes());
        png.extend_from_slice(&12u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth, color type, etc.
        png.extend_from_slice(&[0u8; 4]); // CRC placeholder
        png.extend_from_slice(&vec![0xAA; DEFAULT_READ_MAX_BYTES + 2048]);
        fs::write(ws.path().join("diagram.png"), &png).unwrap();

        // 2. Minimal JPEG header with SOF0 (32x24).
        let jpeg: Vec<u8> = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, // SOF0
            0x00, 0x0B, // length = 11
            0x08, // precision
            0x00, 0x18, // height = 24
            0x00, 0x20, // width = 32
            0x01, 0x01, 0x11, 0x00, // 1 component
            0xFF, 0xD9, // EOI
        ];
        fs::write(ws.path().join("photo.jpg"), &jpeg).unwrap();

        // 3. Minimal WEBP VP8L (8x6).
        let bits: u32 = (8 - 1) | ((6 - 1) << 14);
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&20u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8L");
        webp.extend_from_slice(&5u32.to_le_bytes());
        webp.push(0x2F);
        webp.extend_from_slice(&bits.to_le_bytes());
        fs::write(ws.path().join("sprite.webp"), &webp).unwrap();

        // 4. Minimal GIF89a (4x5).
        let gif = b"GIF89a\x04\x00\x05\x00\x80\x00\x00\x00\x00\x00\xFF\xFF\xFF\x3B";
        fs::write(ws.path().join("icon.gif"), gif).unwrap();

        // Direct multimodal reads for all 4 formats.
        let png_out = tool_read_file_multimodal(ws.path(), &json!({"path": "diagram.png"}));
        assert!(!png_out.is_error, "{}", png_out.text);
        assert!(png_out.text.contains("image/png") && png_out.text.contains("16x12"));
        assert!(!png_out.text.contains('\u{FFFD}'));
        assert_eq!(png_out.images.len(), 1);
        assert_eq!(png_out.images[0].mime, "image/png");
        assert_eq!(png_out.images[0].dimensions, Some((16, 12)));
        assert_eq!(
            png_out.images[0].image.bytes().map(|b| b.len()),
            Some(png.len()),
            "images larger than DEFAULT_READ_MAX_BYTES must re-read full untruncated bytes"
        );

        let jpg_out = tool_read_file_multimodal(ws.path(), &json!({"path": "photo.jpg"}));
        assert!(!jpg_out.is_error, "{}", jpg_out.text);
        assert_eq!(jpg_out.images.len(), 1);
        assert_eq!(jpg_out.images[0].mime, "image/jpeg");
        assert_eq!(jpg_out.images[0].dimensions, Some((32, 24)));

        let webp_out = tool_read_file_multimodal(ws.path(), &json!({"path": "sprite.webp"}));
        assert!(!webp_out.is_error, "{}", webp_out.text);
        assert_eq!(webp_out.images[0].mime, "image/webp");
        assert_eq!(webp_out.images[0].dimensions, Some((8, 6)));

        let gif_out = tool_read_file_multimodal(ws.path(), &json!({"path": "icon.gif"}));
        assert!(!gif_out.is_error, "{}", gif_out.text);
        assert_eq!(gif_out.images[0].mime, "image/gif");
        assert_eq!(gif_out.images[0].dimensions, Some((4, 5)));

        // Tracker staging honors `vision_enabled`: stages when true, omits bytes cleanly when false.
        let tracker = Mutex::new(ReadFileTracker::default());
        let ctx_vis = ReadDedupContext {
            tracker: &tracker,
            call_id: "call-vis-1",
            compaction_epoch: 0,
            mark_seen_only: false,
        };
        let (out_vis, err_vis) = tool_read_file_with_dedup(
            ws.path(),
            &json!({"path": "photo.jpg"}),
            Some(&ctx_vis),
            |_, _| Err("no remote".into()),
        );
        assert!(!err_vis, "{out_vis}");
        assert!(out_vis.contains("attached as multimodal image"));
        assert_eq!(tracker.lock().unwrap().drain_staged_images().len(), 1);

        tracker.lock().unwrap().set_vision_enabled(false);
        let (out_novis, err_novis) = tool_read_file_with_dedup(
            ws.path(),
            &json!({"path": "photo.jpg"}),
            Some(&ctx_vis),
            |_, _| Err("no remote".into()),
        );
        assert!(!err_novis, "{out_novis}");
        assert!(
            out_novis.contains("image/jpeg")
                && out_novis.contains("32x24")
                && out_novis.contains("does not support vision"),
            "{out_novis}"
        );
        assert!(
            tracker.lock().unwrap().drain_staged_images().is_empty(),
            "text-only mode must not stage binary image payloads"
        );
    }

    #[test]
    fn edit_file_mismatch_returns_closest_anchor_line_window_hint() {
        let ws = TempWorkspace::new("edit-anchor");
        let mutex = FileEditMutex::new();
        let mut lines = Vec::new();
        for i in 1..=40 {
            match i {
                22 => lines.push("pub fn compute_checksum(buf: &[u8]) -> u32 {".to_owned()),
                23 => lines.push("    let mut acc: u32 = 0x811c_9dc5;".to_owned()),
                24 => lines.push("    for &byte in buf {".to_owned()),
                25 => lines
                    .push("        acc = acc.wrapping_mul(16777619) ^ u32::from(byte);".to_owned()),
                26 => lines.push("    }".to_owned()),
                27 => lines.push("    acc".to_owned()),
                28 => lines.push("}".to_owned()),
                _ => lines.push(format!("// filler line {i:02}")),
            }
        }
        fs::write(ws.path().join("hash.rs"), lines.join("\n")).unwrap();

        // Target has a typo on line 23 (`0x811c_9dc4` vs `0x811c_9dc5`) and renamed `b` vs `byte`.
        let drifted_target = "\
pub fn compute_checksum(buf: &[u8]) -> u32 {
    let mut acc: u32 = 0x811c_9dc4;
    for &b in buf {
        acc = acc.wrapping_mul(16777619) ^ u32::from(b);";

        let ToolRun::Finished { output, is_error } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "hash.rs",
                "target": drifted_target,
                "replacement": "// replaced"
            }),
            |_| panic!("local edit"),
        ) else {
            panic!("expected finished mismatch");
        };
        assert!(is_error);
        assert!(
            output.contains("Closest match near lines 22–25"),
            "mismatch error must point to exact closest line range: {output}"
        );
        assert!(
            output.contains("0x811c_9dc5"),
            "mismatch error must show the actual closest lines for immediate recovery: {output}"
        );
        assert!(
            output.contains("`read_file`") && !output.contains("read_files"),
            "mismatch hint must reference `read_file` (not retired `read_files`): {output}"
        );

        // Completely unrelated target emits no bogus line-window anchor.
        let ToolRun::Finished {
            output: miss,
            is_error: miss_err,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "hash.rs",
                "target": "zzzz_totally_unrelated_quantum_banana_99999",
                "replacement": "x"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected finished mismatch");
        };
        assert!(miss_err);
        assert!(
            !miss.contains("Closest match near lines"),
            "unrelated target must not emit bogus anchor: {miss}"
        );
    }

    #[test]
    fn read_file_on_directory_returns_error_with_sorted_listing() {
        let ws = TempWorkspace::new("dir-read");
        fs::create_dir_all(ws.path().join("pkg/sub")).unwrap();
        fs::write(ws.path().join("pkg/b.py"), "b").unwrap();
        fs::write(ws.path().join("pkg/a.py"), "a").unwrap();
        fs::create_dir_all(ws.path().join("empty_dir")).unwrap();

        let (out, is_err) = tool_read_file(ws.path(), &json!({"path": "pkg"}));
        assert!(is_err, "directory read must remain an error: {out}");
        assert!(
            out.contains("path is a directory"),
            "directory read must preserve canonical error message: {out}"
        );
        let pos_a = out.find("a.py").expect("listing includes a.py");
        let pos_b = out.find("b.py").expect("listing includes b.py");
        let pos_sub = out.find("sub/").expect("listing marks subdirs with /");
        assert!(
            pos_a < pos_b && pos_b < pos_sub,
            "entries must be sorted: {out}"
        );

        let (empty_out, empty_err) = tool_read_file(ws.path(), &json!({"path": "empty_dir"}));
        assert!(empty_err);
        assert!(
            empty_out.contains("path is a directory (empty)"),
            "{empty_out}"
        );
    }

    #[test]
    fn edit_file_line_range_scoping_and_shifted_line_diff_receipt() {
        let ws = TempWorkspace::new("edit-range-receipt");
        let mutex = FileEditMutex::new();
        let src = (1..=20)
            .map(|i| match i {
                3 => "    let val = 1;".to_owned(),
                15 => "    let val = 1;".to_owned(),
                _ => format!("// line {i:02}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(ws.path().join("dup.rs"), &src).unwrap();

        // 1. Line-range scoping resolves ambiguous short snippet in 1 call!
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "dup.rs",
                "start_line": 14,
                "end_line": 16,
                "target": "let val = 1;",
                "replacement": "let val = 100;\n    let extra_1 = 101;\n    let extra_2 = 102;"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected scoped edit success");
        };
        assert!(
            output.contains("applied 1 replacement(s) to dup.rs"),
            "{output}"
        );
        assert!(
            output.contains("@@ dup.rs:L15-17 (was L15, delta +2; 22 lines) @@"),
            "receipt must include exact post-edit line span & delta: {output}"
        );
        assert!(
            output.contains("  12\t// line 12"),
            "must include 3-line context before: {output}"
        );
        assert!(output.contains("+  15\t    let val = 100;"), "{output}");
        assert!(output.contains("+  17\t    let extra_2 = 102;"), "{output}");
        assert!(
            output.contains("  20\t// line 18"),
            "must show shifted post-edit line numbers after: {output}"
        );

        let after_first = fs::read_to_string(ws.path().join("dup.rs")).unwrap();
        let lines: Vec<&str> = after_first.lines().collect();
        assert_eq!(
            lines[2], "    let val = 1;",
            "line 3 occurrence must stay untouched"
        );
        assert_eq!(lines[14], "    let val = 100;");

        // 2. Multi-edit where edit 1 expands line 3 (+2 lines) and edit 2 edits line 21 (was 19)
        //    emits exact final shifted coordinates for BOTH hunks!
        let ToolRun::Finished {
            output: multi_out,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "dup.rs",
                "edits": [
                    {
                        "start_line": 2,
                        "end_line": 4,
                        "target": "let val = 1;",
                        "replacement": "let val = 10;\n    let val_b = 11;\n    let val_c = 12;"
                    },
                    {
                        "target": "// line 19",
                        "replacement": "// line 19 edited"
                    }
                ]
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected multi_edit success");
        };
        assert!(
            multi_out.contains("@@ dup.rs:L3-5 (was L3, delta +2; 24 lines) @@"),
            "{multi_out}"
        );
        assert!(
            multi_out.contains("@@ dup.rs:L23 (was L21, shifted +2; 24 lines) @@"),
            "second hunk must report exact shifted post-edit line L23: {multi_out}"
        );

        // 3. Target missing inside requested line range attaches full-file closest anchor hint!
        let ToolRun::Finished {
            output: miss_out,
            is_error: true,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "dup.rs",
                "start_line": 1,
                "end_line": 3,
                "target": "let val = 100;",
                "replacement": "let val = 200;"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected scoped miss error");
        };
        assert!(miss_out.contains("not found in lines 1-3"), "{miss_out}");
        assert!(
            miss_out.contains("Closest match near lines 17–17")
                && miss_out.contains("let val = 100;"),
            "scoped miss must still attach full-file closest-anchor hint: {miss_out}"
        );
    }

    #[test]
    fn edit_file_ast_symbol_targeting_replaces_cleanly_and_fails_closed_with_candidates() {
        let ws = TempWorkspace::new("edit-ast-symbol");
        let mutex = FileEditMutex::new();
        let rs_src = "\
/// Leading doc comment must be preserved.
pub struct Engine {
    pub factor: i32,
}

impl Engine {
    pub fn compute(&self, x: i32) -> i32 {
        x * self.factor
    }

    pub fn helper(&self) -> i32 {
        let base = 1;
        base
    }
}

pub struct Other;
impl Other {
    pub fn helper(&self) -> i32 {
        let base = 1;
        base
    }
}
";
        fs::write(ws.path().join("engine.rs"), rs_src).unwrap();

        // 1. Replace whole method via `Struct::method` without transcribing old body;
        //    unindented replacement automatically inherits enclosing 4-space indent!
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "engine.rs",
                "symbol": "Engine::compute",
                "replacement": "pub fn compute(&self, x: i32) -> i32 {\n    let doubled = x * 2;\n    doubled * self.factor\n}"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected symbol replacement success");
        };
        assert!(
            output.contains("applied 1 replacement(s) to engine.rs"),
            "{output}"
        );
        assert!(
            output.contains("@@ engine.rs:L8-9 (was L8, delta +1; 24 lines) @@")
                && output.contains("   7\t    pub fn compute(&self, x: i32) -> i32 {")
                && output.contains("+   8\t        let doubled = x * 2;"),
            "symbol edit receipt must show minimal shifted hunk + 3-line context: {output}"
        );
        let after = fs::read_to_string(ws.path().join("engine.rs")).unwrap();
        assert!(
            after.contains("    pub fn compute(&self, x: i32) -> i32 {\n        let doubled = x * 2;\n        doubled * self.factor\n    }"),
            "unindented replacement must inherit method indentation cleanly:\n{after}"
        );
        assert!(after.contains("/// Leading doc comment must be preserved."));

        // 2. Replace whole struct via `symbol: "Engine"` (must NOT collide with `impl Engine`),
        //    preserving leading `///` doc comment.
        let ToolRun::Finished {
            output: struct_out,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "engine.rs",
                "symbol": "Engine",
                "replacement": "pub struct Engine {\n    pub factor: i64,\n}"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected struct symbol replacement");
        };
        assert!(struct_out.contains("pub factor: i64"), "{struct_out}");
        let after_struct = fs::read_to_string(ws.path().join("engine.rs")).unwrap();
        assert!(after_struct.contains("/// Leading doc comment must be preserved.\npub struct Engine {\n    pub factor: i64,\n}"));

        // 3. Symbol + target disambiguates `let base = 1;` strictly inside `Other::helper`
        //    (leaving `Engine::helper`'s identical line untouched)!
        let ToolRun::Finished {
            output: scoped_sym_out,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "engine.rs",
                "symbol": "Other::helper",
                "target": "let base = 1;",
                "replacement": "let base = 42;"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected symbol-scoped target edit");
        };
        assert!(
            scoped_sym_out.contains("let base = 42;"),
            "{scoped_sym_out}"
        );
        let after_scoped = fs::read_to_string(ws.path().join("engine.rs")).unwrap();
        assert_eq!(
            after_scoped.matches("let base = 1;").count(),
            1,
            "Engine::helper must remain untouched:\n{after_scoped}"
        );
        assert_eq!(
            after_scoped.matches("let base = 42;").count(),
            1,
            "Other::helper must be updated:\n{after_scoped}"
        );

        // 4. Ambiguous short symbol (`helper` on both `Engine` and `Other`) MUST reject fail-closed with candidate list!
        let ToolRun::Finished {
            output: amb_out,
            is_error: true,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "engine.rs",
                "symbol": "helper",
                "replacement": "pub fn helper(&self) -> i32 { 9 }"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected fail-closed ambiguous symbol refusal");
        };
        assert!(
            amb_out.contains("[symbol_ambiguous]")
                && amb_out.contains("Engine::helper")
                && amb_out.contains("Other::helper"),
            "ambiguous symbol error must list all candidates: {amb_out}"
        );

        // 5. Unmatched symbol MUST reject fail-closed with available symbols!
        let ToolRun::Finished {
            output: miss_out,
            is_error: true,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "engine.rs",
                "symbol": "Engine::does_not_exist",
                "replacement": "fn nope() {}"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected fail-closed unmatched symbol refusal");
        };
        assert!(
            miss_out.contains("[symbol_not_found]")
                && miss_out.contains("Engine::compute")
                && miss_out.contains("Engine::helper"),
            "unmatched symbol error must list available symbols: {miss_out}"
        );

        // 6. Python class method supports BOTH `Pipeline.build` and `Pipeline::build`!
        fs::write(
            ws.path().join("pipe.py"),
            "class Pipeline:\n    def build(self):\n        return 1\n",
        )
        .unwrap();
        let ToolRun::Finished {
            output: py_out,
            is_error: false,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "pipe.py",
                "symbol": "Pipeline::build",
                "replacement": "    def build(self):\n        return 99"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected python symbol replacement");
        };
        assert!(py_out.contains("return 99"), "{py_out}");
        assert_eq!(
            fs::read_to_string(ws.path().join("pipe.py")).unwrap(),
            "class Pipeline:\n    def build(self):\n        return 99\n"
        );

        // 7. Unsupported extension fails closed cleanly.
        fs::write(ws.path().join("notes.txt"), "plain text\n").unwrap();
        let ToolRun::Finished {
            output: unsup_out,
            is_error: true,
        } = tool_edit_file(
            ws.path(),
            &mutex,
            &json!({
                "path": "notes.txt",
                "symbol": "plain",
                "replacement": "other"
            }),
            |_| panic!("local edit"),
        )
        else {
            panic!("expected unsupported extension refusal");
        };
        assert!(unsup_out.contains("[symbol_unsupported]"), "{unsup_out}");
    }

    #[test]
    fn apply_patch_codex_v4a_full_matrix_add_update_delete_move_crlf_rollback_and_hints() {
        let ws = TempWorkspace::new("patch-v4a");
        let mutex = FileEditMutex::new();

        // Prepare files:
        // - `dup.rs`: two functions with identical body (`fn alpha` and `fn beta`) + CRLF endings
        // - `legacy.rs`: will be updated AND moved via `*** Move to: modern/service.rs`
        // - `trash.txt`: will be deleted via `*** Delete File:`
        fs::write(
            ws.path().join("dup.rs"),
            "fn alpha() {\r\n    let v = 1;\r\n    println!(\"{v}\");\r\n}\r\n\r\nfn beta() {\r\n    let v = 1;\r\n    println!(\"{v}\");\r\n}\r\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("legacy.rs"),
            "pub fn version() -> &'static str {\n    \"v1\"\n}\n",
        )
        .unwrap();
        fs::write(ws.path().join("trash.txt"), "obsolete\n").unwrap();

        // 1. Multi-file Codex V4A patch exercising Add, Update (with semantic `@@ fn beta()`
        //    and CRLF preservation), Move to + Update, and Delete in one atomic transaction!
        let v4a_patch = "\
*** Begin Patch
*** Add File: created/hello.rs
+pub fn hello() -> i32 {
+    42
+}
*** Update File: dup.rs
@@ fn beta()
     let v = 1;
-    println!(\"{v}\");
+    let doubled = v * 2;
+    println!(\"{doubled}\");
*** Update File: legacy.rs
*** Move to: modern/service.rs
@@ fn version
-    \"v1\"
+    \"v2\"
*** Delete File: trash.txt
*** End Patch
";
        let (msg, is_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": v4a_patch}));
        assert!(!is_err, "Codex V4A patch failed: {msg}");
        assert!(msg.contains("applied patch to 4 file(s)"), "{msg}");
        assert!(
            msg.contains("@@ created/hello.rs:L1-3 (created; 3 lines) @@"),
            "receipt must include created file snippet: {msg}"
        );
        assert!(
            msg.contains("@@ dup.rs:L8-9 (was L8, delta +1; 10 lines) @@"),
            "receipt must include exact shifted post-edit hunk for dup.rs: {msg}"
        );
        assert!(
            msg.contains("@@ legacy.rs -> modern/service.rs (moved + updated; 3 lines) @@"),
            "receipt must include move receipt: {msg}"
        );
        assert!(msg.contains("@@ trash.txt (deleted) @@"), "{msg}");

        // Verify disk contents + CRLF preservation + move deletion + file deletion!
        assert_eq!(
            fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
            "pub fn hello() -> i32 {\n    42\n}\n"
        );
        let dup_after = fs::read_to_string(ws.path().join("dup.rs")).unwrap();
        assert!(
            dup_after.contains("fn alpha() {\r\n    let v = 1;\r\n    println!(\"{v}\");\r\n}"),
            "fn alpha must remain untouched with CRLF: {dup_after:?}"
        );
        assert!(
            dup_after.contains("fn beta() {\r\n    let v = 1;\r\n    let doubled = v * 2;\r\n    println!(\"{doubled}\");\r\n}"),
            "fn beta must be updated with CRLF preserved: {dup_after:?}"
        );
        assert!(
            !ws.path().join("legacy.rs").exists(),
            "moved source must be removed"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("modern/service.rs")).unwrap(),
            "pub fn version() -> &'static str {\n    \"v2\"\n}\n"
        );
        assert!(
            !ws.path().join("trash.txt").exists(),
            "deleted file must be removed"
        );

        // 2. Hunk mismatch in V4A (AND unified diff) attaches `find_closest_anchor_window`
        //    numbered recovery hints for 1-turn self-correction!
        let bad_v4a = "\
*** Begin Patch
*** Update File: dup.rs
@@ fn beta()
     let v = 1;
-    let double_typo = v * 2;
+    let doubled = v * 3;
*** End Patch
";
        let (hint_msg, hint_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": bad_v4a}));
        assert!(hint_err, "mismatched V4A hunk must fail");
        assert!(
            hint_msg.contains("[hunk_not_found]")
                && hint_msg.contains("Closest match near lines")
                && hint_msg.contains("let doubled = v * 2;")
                && hint_msg.contains("`read_file`"),
            "apply_patch mismatch must attach closest-anchor numbered recovery hint: {hint_msg}"
        );

        // 3. Atomic multi-file rollback for Codex V4A including Move-to!
        //    File 1 updates `created/hello.rs`, File 2 moves `modern/service.rs -> moved2.rs`,
        //    File 3 fails to create under regular file `blocker`.
        //    On failure, `created/hello.rs` AND `modern/service.rs` MUST be restored verbatim
        //    and `moved2.rs` MUST NOT exist!
        fs::write(ws.path().join("blocker"), "not-a-dir").unwrap();
        let rb_v4a = "\
*** Begin Patch
*** Update File: created/hello.rs
@@ pub fn hello
-    42
+    999
*** Update File: modern/service.rs
*** Move to: moved2.rs
@@ fn version
-    \"v2\"
+    \"v3\"
*** Add File: blocker/impossible.rs
+fn boom() {}
*** End Patch
";
        let (rb_msg, rb_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": rb_v4a}));
        assert!(rb_err && rb_msg.contains("rolled back"), "{rb_msg}");
        assert_eq!(
            fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
            "pub fn hello() -> i32 {\n    42\n}\n",
            "file 1 must roll back to exact preimage"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("modern/service.rs")).unwrap(),
            "pub fn version() -> &'static str {\n    \"v2\"\n}\n",
            "moved source file must be restored on rollback"
        );
        assert!(
            !ws.path().join("moved2.rs").exists(),
            "moved destination file must be removed on rollback"
        );

        // 4. Path escape via V4A `*** Move to:` is refused before locking/mutating!
        let escape_v4a = "\
*** Begin Patch
*** Update File: modern/service.rs
*** Move to: ../outside.rs
*** End Patch
";
        let (esc_msg, esc_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": escape_v4a}));
        assert!(
            esc_err && esc_msg.contains("escapes workspace root"),
            "{esc_msg}"
        );
        assert!(ws.path().join("modern/service.rs").exists());

        // 5. Unified diff hunk mismatch also attaches `find_closest_anchor_window` numbered recovery hint!
        let bad_unified = "\
--- a/dup.rs
+++ b/dup.rs
@@ -6,3 +6,3 @@
 fn beta() {
-    let v = 999;
+    let v = 2;
";
        let (u_hint, u_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": bad_unified}));
        assert!(u_err, "mismatched unified diff hunk must fail");
        assert!(
            u_hint.contains("[hunk_not_found]")
                && u_hint.contains("Closest match near lines")
                && u_hint.contains("let v = 1;")
                && u_hint.contains("`read_file`"),
            "unified diff mismatch must attach closest-anchor recovery hint: {u_hint}"
        );

        // 6. Codex V4A `*** End of File` anchor and uniform indent drift work cleanly!
        let indent_v4a = "\
*** Begin Patch
*** Update File: created/hello.rs
@@ pub fn hello
-42
+84
*** End Patch
";
        let (ind_msg, ind_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": indent_v4a}));
        assert!(!ind_err, "uniform indent drift V4A must apply: {ind_msg}");
        assert_eq!(
            fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
            "pub fn hello() -> i32 {\n    84\n}\n"
        );

        let eof_v4a = "\
*** Begin Patch
*** Update File: created/hello.rs
@@
-    84
+    128
 }
*** End of File
*** End Patch
";
        let (eof_msg, eof_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": eof_v4a}));
        assert!(!eof_err, "EOF-anchored V4A hunk must apply: {eof_msg}");
        assert_eq!(
            fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
            "pub fn hello() -> i32 {\n    128\n}\n"
        );
    }
}
