use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::planner::LiveSnapshot;
use super::probe::{http_get_json, tail_lines};

pub(super) const DEFAULT_SERVER_PORT: u16 = 15000;
pub(super) const DEFAULT_SUPERVISOR_PORT: u16 = 15001;

pub(super) fn lock_exclusive(file: &fs::File, path: &Path) -> Result<(), String> {
    super::file_lock::lock_exclusive(file, path)
}

/// Matches `packages/tofu-server/tests/server_binary.rs` startup bound.
pub(super) const EPHEMERAL_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Matches `scripts/deploy_local.sh` post-restart digest poll bound.
pub(super) const LIVE_DIGEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Loopback HTTP probe I/O timeout (matches `scripts/smoke_server.sh`'s `curl -m 10`).
pub(super) const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);

// ── Git, digest & script helpers ────────────────────────────────────────────

pub(super) const STREAM_HASH_BUF_BYTES: usize = 64 * 1024;

pub(super) fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::io::Errno;

        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| match err {
            Errno::LOOP => io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to follow symbolic link",
            ),
            Errno::ISDIR | Errno::NXIO => {
                io::Error::new(io::ErrorKind::InvalidData, "path must be a regular file")
            }
            other => io::Error::from(other),
        })?;
        File::from(fd)
    };
    #[cfg(not(target_os = "linux"))]
    let file = {
        let link_meta = fs::symlink_metadata(path)?;
        if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path must be a regular file",
            ));
        }
        File::open(path)?
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "path must be a regular file",
        ));
    }
    Ok(file)
}

pub(super) fn read_regular_nofollow_to_string_bounded(
    path: &Path,
    max_bytes: u64,
) -> io::Result<String> {
    let file = open_regular_nofollow(path)?;
    let meta = file.metadata()?;
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} exceeds maximum allowed size of {max_bytes} bytes",
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(STREAM_HASH_BUF_BYTES as u64) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} exceeds maximum allowed size of {max_bytes} bytes",
                path.display()
            ),
        ));
    }
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn sha256_regular_nofollow(path: &Path) -> Option<String> {
    let max_bytes = crate::api_v4::MAX_STREAMING_BUDGET_BYTES as u64;
    let file = open_regular_nofollow(path).ok()?;
    if file.metadata().ok()?.len() > max_bytes {
        return None;
    }
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_HASH_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return None;
        }
        hasher.update(&buf[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FileIdentity {
    #[cfg(unix)]
    Inode(u64, u64),
    #[cfg(not(unix))]
    Path(PathBuf),
}

fn file_identity(path: &Path) -> Result<FileIdentity, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        Ok(FileIdentity::Inode(meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(FileIdentity::Path(
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        ))
    }
}

pub(super) fn sha256_file_with_len(path: &Path) -> Result<(String, u64), String> {
    let mut file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_HASH_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

pub(super) fn sha256_file(path: &Path) -> Result<String, String> {
    sha256_file_with_len(path).map(|(digest, _)| digest)
}

/// Stream-hash `paths` with a 64 KiB buffer, deduplicating hardlinks/aliases
/// that share the same `(dev, ino)` inode and hashing distinct files
/// concurrently via `std::thread::scope`. Returns `(sha256_hex, byte_len)` in
/// the exact input order.
pub(super) fn hash_files_dedup(paths: &[&Path]) -> Result<Vec<(String, u64)>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut unique_paths: Vec<&Path> = Vec::with_capacity(paths.len());
    let mut id_to_slot: HashMap<FileIdentity, usize> = HashMap::with_capacity(paths.len());
    let mut path_slots: Vec<usize> = Vec::with_capacity(paths.len());
    for &path in paths {
        let id = file_identity(path)?;
        let slot = match id_to_slot.get(&id) {
            Some(&existing) => existing,
            None => {
                let next = unique_paths.len();
                id_to_slot.insert(id, next);
                unique_paths.push(path);
                next
            }
        };
        path_slots.push(slot);
    }
    let unique_results: Vec<Result<(String, u64), String>> = if unique_paths.len() == 1 {
        vec![sha256_file_with_len(unique_paths[0])]
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = unique_paths
                .iter()
                .map(|&path| scope.spawn(move || sha256_file_with_len(path)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("file hashing thread panicked".to_owned()))
                })
                .collect()
        })
    };
    let mut resolved: Vec<(String, u64)> = Vec::with_capacity(unique_results.len());
    for res in unique_results {
        resolved.push(res?);
    }
    Ok(path_slots
        .into_iter()
        .map(|slot| resolved[slot].clone())
        .collect())
}

pub(super) fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub(super) fn short_hash(value: &str) -> &str {
    &value[..value.len().min(12)]
}

pub(super) fn git_head(root: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("git rev-parse HEAD: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RevisionGuard {
    pub(super) blocked: bool,
    pub(super) commits_behind_running: Option<u64>,
    pub(super) commits_behind_main: Option<u64>,
    pub(super) main_revision: Option<String>,
    pub(super) reason: Option<String>,
}

fn git_ref_revision(root: &Path, git_ref: &str) -> Option<String> {
    let out = Command::new("git")
        .args([
            "-C",
            &root.to_string_lossy(),
            "rev-parse",
            "--verify",
            "--quiet",
            git_ref,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let rev = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())).then_some(rev)
}

fn git_strict_ancestor_distance(root: &Path, older: &str, newer: &str) -> Option<u64> {
    if older.is_empty() || newer.is_empty() || older == newer {
        return None;
    }
    let root_s = root.to_string_lossy();
    let status = Command::new("git")
        .args(["-C", &root_s, "merge-base", "--is-ancestor", older, newer])
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    let count = Command::new("git")
        .args([
            "-C",
            &root_s,
            "rev-list",
            "--count",
            &format!("{older}..{newer}"),
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(1)
        .max(1);
    Some(count)
}

/// Refuse shipping a revision that is strictly older than (an ancestor of) the
/// currently running release or local `refs/heads/main`, unless the caller
/// explicitly opts into `--allow-rollback`.
pub(super) fn check_revision_guard(
    root: &Path,
    head: &str,
    running_revision: Option<&str>,
) -> RevisionGuard {
    let commits_behind_running = running_revision
        .filter(|rev| rev.len() == 40)
        .and_then(|rev| git_strict_ancestor_distance(root, head, rev));
    let main_revision = git_ref_revision(root, "refs/heads/main");
    let commits_behind_main = main_revision
        .as_deref()
        .and_then(|main_rev| git_strict_ancestor_distance(root, head, main_rev));

    let mut details = Vec::new();
    if let (Some(n), Some(running)) = (commits_behind_running, running_revision) {
        details.push(format!(
            "{n} commit(s) behind live running revision {}",
            short_hash(running)
        ));
    }
    if let (Some(n), Some(main_rev)) = (commits_behind_main, main_revision.as_deref()) {
        details.push(format!(
            "{n} commit(s) behind local main {}",
            short_hash(main_rev)
        ));
    }
    let blocked = !details.is_empty();
    let reason = blocked.then(|| {
        format!(
            "refusing to ship stale revision {} ({}); update to latest main or pass --allow-rollback explicitly",
            short_hash(head),
            details.join(" and ")
        )
    });
    RevisionGuard {
        blocked,
        commits_behind_running,
        commits_behind_main,
        main_revision,
        reason,
    }
}

/// Fail fast before building or touching `data/releases/` when a live
/// `tofu-manager` advertises an explicit canonical project allow-list that does
/// not include `root` (avoiding late HTTP 403 at `/restart` and dangling
/// temporary-worktree symlinks).
pub(super) fn check_supervisor_project_allowlist(
    root: &Path,
    live: &LiveSnapshot,
) -> Result<(), String> {
    if !live.manager_up || live.manager_allowed_projects.is_empty() {
        return Ok(());
    }
    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let matched = live.manager_allowed_projects.iter().any(|allowed| {
        let p = Path::new(allowed);
        let canonical_allowed = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        canonical_allowed == canonical_root
    });
    if matched {
        return Ok(());
    }
    Err(format!(
        "refusing to ship from non-allowlisted root {}: live tofu-manager allow-list only permits canonical checkout [{}]; run `make ship` from that canonical checkout (or use `make verify-live` in an isolated worktree)",
        canonical_root.display(),
        live.manager_allowed_projects.join(", ")
    ))
}

pub(super) fn git_changed_files_since(
    root: &Path,
    base_rev: Option<&str>,
) -> Result<Vec<String>, String> {
    use crate::git_changes::{diff, records};
    let mut files = BTreeSet::new();
    if let Some(base) = base_rev.filter(|s| !s.is_empty()) {
        files.extend(diff(root, &format!("{base}..HEAD"))?);
    }
    // Keep staged and unstaged changes, even if they cancel one another.
    // With rename detection off every porcelain v1 record is "XY <path>".
    for record in records(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=no",
            "--",
            ".",
            ":(exclude)static/vite",
            ":(exclude)static/.vite-build-*",
            ":(exclude)static/.vite-restore-*",
            ":(exclude)static/.vite-old-*",
        ],
    )? {
        let name = record
            .get(3..)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("unexpected git status record: {record:?}"))?;
        files.insert(name.to_owned());
    }
    Ok(files.into_iter().collect())
}

pub(super) fn measure_frontend_bundle(root: &Path) -> Result<Value, String> {
    measure_frontend_at(root, root)
}

pub(super) fn measure_frontend_at(root: &Path, output: &Path) -> Result<Value, String> {
    let tool = root.join("scripts/frontend_bundle_digest.mjs");
    let out = Command::new("node")
        .arg(&tool)
        .arg("--project")
        .arg(output)
        .arg("--path")
        .arg("static/vite")
        .output()
        .map_err(|e| format!("run frontend_bundle_digest.mjs: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "frontend bundle missing or malformed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| "frontend_bundle_digest.mjs produced empty output".to_owned())?;
    serde_json::from_str(last_line)
        .map_err(|e| format!("parse frontend_bundle_digest.mjs JSON: {e}"))
}

pub(super) fn build_frontend_bundle(
    root: &Path,
    scratch: &Path,
    quiet: bool,
) -> Result<u64, String> {
    run_frontend_builder(root, scratch, quiet, false)
}

pub(super) fn build_frontend_stage(root: &Path, stage: &Path, quiet: bool) -> Result<u64, String> {
    run_frontend_builder(root, stage, quiet, true)
}

fn run_frontend_builder(
    root: &Path,
    scratch: &Path,
    quiet: bool,
    staged: bool,
) -> Result<u64, String> {
    let started = Instant::now();
    if !quiet {
        eprintln!("[ship] building frontend bundle (npm run build:frontend)...");
    }
    let mut builder = Command::new("npm");
    builder.args(["run", "build:frontend"]);
    if staged {
        builder.args(["--", "--stage"]).arg(scratch);
    }
    let out = builder
        .current_dir(root)
        .env("TMPDIR", scratch)
        .env("TOFU_FRONTEND_BUDGET_POLICY", "report")
        .output()
        .map_err(|e| format!("spawn npm run build:frontend: {e}"))?;
    if !out.status.success() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Err(format!(
            "npm run build:frontend failed (exit {:?}):\n{}",
            out.status.code(),
            tail_lines(&combined, 25)
        ));
    }
    Ok(started.elapsed().as_millis() as u64)
}

pub(super) fn run_smoke_gate(
    root: &Path,
    base_url: &str,
    expected_manifest_sha: Option<&str>,
    scratch: &Path,
) -> (bool, i32, u64, String) {
    let started = Instant::now();
    let mut cmd = Command::new("bash");
    cmd.arg(root.join("scripts/smoke_server.sh"))
        .arg(base_url)
        .current_dir(root)
        .env("TMPDIR", scratch);
    if let Some(sha) = expected_manifest_sha {
        cmd.env("TOFU_SMOKE_FRONTEND_MANIFEST_SHA256", sha);
    }
    match cmd.output() {
        Ok(out) => {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (
                out.status.success(),
                out.status.code().unwrap_or(-1),
                started.elapsed().as_millis() as u64,
                tail_lines(&combined, 15),
            )
        }
        Err(e) => (
            false,
            -1,
            started.elapsed().as_millis() as u64,
            format!("spawn smoke_server.sh failed: {e}"),
        ),
    }
}

pub(super) fn project_status(root: &Path, supervisor_url: &str) -> Option<Value> {
    let encoded_root: String = root
        .to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    match http_get_json(
        supervisor_url,
        &format!("/status?projectPath={encoded_root}"),
    ) {
        Ok((200, status)) => Some(status),
        _ => None,
    }
}

/// The manager may prepare a different storage binary during restart.
/// Only the generation matching the observed server can attest its selection.
pub(super) fn running_storage_sha(status: &Value, pid: u32, server_sha: &str) -> Option<String> {
    let restart = status.get("lastRestart")?;
    if pid == 0
        || server_sha.is_empty()
        || status.get("pid")?.as_u64()? != u64::from(pid)
        || restart.get("workerPid")?.as_u64()? != u64::from(pid)
        || restart.get("outcome")?.as_str()? != "spawned"
        || restart.get("serverBinarySha256")?.as_str()? != server_sha
        || status.pointer("/nativeStorageService/state")?.as_str()? != "ready"
    {
        return None;
    }
    let sha = restart.get("storageBinarySha256")?.as_str()?;
    (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sha.to_owned())
}

pub(super) fn inspect_live(root: &Path, server_url: &str, supervisor_url: &str) -> LiveSnapshot {
    let mut snap = LiveSnapshot::default();

    if let Ok((200, health)) = http_get_json(server_url, "/api/health") {
        snap.server_up = health.get("ok").and_then(Value::as_bool) == Some(true);
        snap.server_pid = health
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        snap.live_boot_id = health
            .get("bootId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        snap.running_binary_sha = health
            .pointer("/codeFingerprint/digest")
            .and_then(Value::as_str)
            .map(str::to_owned);
        snap.live_frontend_ok = health
            .pointer("/frontend/ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.live_frontend_degraded = health
            .pointer("/frontend/degraded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }

    if let Ok((200, mgr_health)) = http_get_json(supervisor_url, "/health") {
        snap.manager_up = mgr_health.get("ok").and_then(Value::as_bool) == Some(true);
        snap.manager_running_sha = mgr_health
            .pointer("/executable/sha256")
            .or_else(|| mgr_health.get("binarySha256"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        snap.manager_published = mgr_health
            .pointer("/image/published")
            .or_else(|| mgr_health.pointer("/executable/published"))
            .and_then(Value::as_bool);
        snap.manager_identity = mgr_health
            .get("identity")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        snap.manager_allowed_projects = mgr_health
            .get("projects")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        snap.manager_source_project_path = mgr_health
            .get("sourceProjectPath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    if let Some(sup_status) = project_status(root, supervisor_url) {
        if let (true, Some(pid), Some(sha)) = (
            snap.server_up,
            snap.server_pid,
            snap.running_binary_sha.as_deref(),
        ) {
            snap.running_tofu_db_sha = running_storage_sha(&sup_status, pid, sha);
        }
        snap.running_revision = sup_status
            .pointer("/workerRuntime/sourceRevision")
            .or_else(|| sup_status.pointer("/lastRestart/serverSourceRevision"))
            .and_then(Value::as_str)
            .filter(|s| s.len() == 40)
            .map(str::to_owned);
    }

    let max_bytes = crate::api_v4::MAX_STREAMING_BUDGET_BYTES as u64;
    let current_slot = root.join("data/releases/current");
    if let Ok(resolved) = fs::canonicalize(&current_slot) {
        snap.has_slot_server = resolved.join("tofu-server").is_file();
        snap.has_slot_engine = resolved.join("tofu-engine").is_file();
        snap.has_slot_sql_authority = resolved.join("tofu-sql-authority").is_file();
        if let Ok(manifest_text) =
            read_regular_nofollow_to_string_bounded(&resolved.join("manifest.json"), max_bytes)
        {
            if let Ok(manifest) = serde_json::from_str::<Value>(&manifest_text) {
                snap.release_slot_sha = manifest
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if snap.running_revision.is_none() {
                    snap.running_revision = manifest
                        .get("sourceRevision")
                        .and_then(Value::as_str)
                        .filter(|s| s.len() == 40)
                        .map(str::to_owned);
                }
            }
        }
        let receipt_path = resolved.join("deploy-receipt.json");
        if let Ok(receipt_text) = read_regular_nofollow_to_string_bounded(&receipt_path, max_bytes)
        {
            if let Ok(receipt) = serde_json::from_str::<Value>(&receipt_text) {
                snap.release_slot_verified =
                    receipt.get("state").and_then(Value::as_str) == Some("verified");
                snap.release_slot_frontend_manifest_sha =
                    super::deploy::read_receipt_frontend_manifest_sha(&receipt_path);
            }
        }
    }

    let mgr_current = root.join("data/releases/manager-current/tofu-manager");
    let mgr_bin = mgr_current.is_file().then_some(mgr_current);
    let tofu_db_bin = {
        let target_p = target_dir(root).join("release/tofu-db");
        if target_p.is_file() {
            Some(target_p)
        } else {
            let slot_p = root.join("data/releases/current/tofu-db");
            slot_p.is_file().then_some(slot_p)
        }
    };
    snap.has_slot_manager = mgr_bin.is_some();
    snap.has_tofu_db = tofu_db_bin.is_some();
    match (mgr_bin.as_deref(), tofu_db_bin.as_deref()) {
        (Some(mgr_p), Some(db_p)) => {
            let (mgr_sha, db_sha) = std::thread::scope(|scope| {
                let h_mgr = scope.spawn(|| sha256_file(mgr_p).ok());
                let db_sha = sha256_file(db_p).ok();
                let mgr_sha = h_mgr.join().ok().flatten();
                (mgr_sha, db_sha)
            });
            snap.manager_published_sha = mgr_sha;
            snap.tofu_db_sha = db_sha;
        }
        (Some(mgr_p), None) => {
            snap.manager_published_sha = sha256_file(mgr_p).ok();
        }
        (None, Some(db_p)) => {
            snap.tofu_db_sha = sha256_file(db_p).ok();
        }
        (None, None) => {}
    }

    let disk_manifest = root.join("static/vite/manifest.json");
    snap.disk_frontend_manifest_sha = sha256_regular_nofollow(&disk_manifest);
    snap.frontend_bundle_present = snap.disk_frontend_manifest_sha.is_some();
    snap
}

pub(super) fn target_dir(root: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("CARGO_TARGET_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            return if candidate.is_absolute() {
                candidate
            } else {
                root.join(candidate)
            };
        }
    }
    root.join("target")
}

pub(super) struct TempDirDrop(pub(super) PathBuf);

impl Drop for TempDirDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_files_dedup_streams_multi_chunk_and_deduplicates_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let server = tmp.path().join("tofu-server");
        let engine = tmp.path().join("tofu-engine");
        let sql = tmp.path().join("tofu-sql-authority");

        let large: Vec<u8> = (0..(STREAM_HASH_BUF_BYTES * 2 + 123))
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        let small = b"sql-authority-payload";
        fs::write(&server, &large).unwrap();
        fs::hard_link(&server, &engine).unwrap();
        fs::write(&sql, small).unwrap();

        let digests = hash_files_dedup(&[&server, &engine, &sql]).unwrap();
        assert_eq!(digests.len(), 3);
        let expected_large = sha256_bytes(&large);
        let expected_small = sha256_bytes(small);
        assert_eq!(digests[0], (expected_large.clone(), large.len() as u64));
        assert_eq!(digests[1], (expected_large, large.len() as u64));
        assert_eq!(digests[2], (expected_small, small.len() as u64));
        assert_eq!(sha256_file(&server).unwrap(), digests[0].0);
    }

    #[test]
    fn open_regular_nofollow_rejects_symlink_dir_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let regular = tmp.path().join("manifest.json");
        fs::write(&regular, b"hello").unwrap();
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&regular, 5).unwrap(),
            "hello"
        );
        let over = read_regular_nofollow_to_string_bounded(&regular, 4).unwrap_err();
        assert_eq!(over.kind(), io::ErrorKind::InvalidData);

        let sparse = tmp.path().join("sparse.json");
        let sparse_file = File::create(&sparse).unwrap();
        sparse_file.set_len(1024).unwrap();
        drop(sparse_file);
        let sparse_err = read_regular_nofollow_to_string_bounded(&sparse, 512).unwrap_err();
        assert_eq!(sparse_err.kind(), io::ErrorKind::InvalidData);

        let missing = tmp.path().join("missing.json");
        assert_eq!(
            open_regular_nofollow(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            open_regular_nofollow(tmp.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        #[cfg(unix)]
        {
            let link = tmp.path().join("manifest-link.json");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            assert_eq!(
                open_regular_nofollow(&link).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                read_regular_nofollow_to_string_bounded(&link, 64)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );

            let dangling = tmp.path().join("dangling.json");
            std::os::unix::fs::symlink(tmp.path().join("nope"), &dangling).unwrap();
            assert_eq!(
                open_regular_nofollow(&dangling).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );

            let fifo = tmp.path().join("pipe");
            let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
            assert!(status.success(), "mkfifo failed");
            let fifo_bg = fifo.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = tx.send(
                    open_regular_nofollow(&fifo_bg)
                        .map(|_| ())
                        .map_err(|e| e.kind()),
                );
            });
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Err(kind)) => {
                    handle.join().unwrap();
                    assert_eq!(kind, io::ErrorKind::InvalidData);
                }
                Ok(Ok(())) => {
                    handle.join().unwrap();
                    panic!("open_regular_nofollow accepted FIFO");
                }
                Err(_) => {
                    let _ = fs::OpenOptions::new().write(true).open(&fifo);
                    let _ = handle.join();
                    panic!("open_regular_nofollow blocked on FIFO");
                }
            }
        }
    }
}
