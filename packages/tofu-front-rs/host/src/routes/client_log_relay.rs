//! Format a bounded browser relay burst and acknowledge its durable append.

use crate::routes::{local_now, memory::value_as_py_str};
#[cfg(unix)]
use rustix::fs::{open, openat, Mode, OFlags};
use serde_json::Value;
use std::fmt::Write as _;
use std::fs::DirBuilder;
#[cfg(unix)]
use std::fs::File;
use std::io::{self, Write};
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use tofu_browser::network_evidence::redact_text;

#[cfg(unix)]
const LOG_FILE_MODE: u32 = 0o600;
const MAX_ENTRIES: usize = 200;
const MAX_MESSAGE_CHARS: usize = 1_000;
const MAX_SESSION_CHARS: usize = 16;

fn is_truthy(val: Option<&Value>) -> bool {
    tofu_contracts::py_compat::py_truthy_opt(val)
}

#[cfg(unix)]
fn secure_private_log_file(file: &File) -> io::Result<()> {
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(io::Error::other("Diagnostic target is not a regular file"));
    }
    if (info.permissions().mode() & 0o7777) != LOG_FILE_MODE {
        file.set_permissions(std::fs::Permissions::from_mode(LOG_FILE_MODE))?;
    }
    Ok(())
}

fn single_line(value: &str, max_chars: usize, message: bool) -> String {
    let mut line = String::new();
    for ch in redact_text(value).chars().take(max_chars) {
        match ch {
            '\n' | '\u{85}' | '\u{2028}' | '\u{2029}' if message => line.push_str(" ⏎ "),
            '\u{2028}' | '\u{2029}' => line.push(' '),
            ch if ch.is_control() => line.push(' '),
            ch => line.push(ch),
        }
    }
    line
}

pub(super) fn append(
    log_dir: &Path,
    request_id: &str,
    session: &str,
    entries: &[Value],
) -> io::Result<(usize, usize)> {
    let dropped = entries.len().saturating_sub(MAX_ENTRIES);
    let session = single_line(session, MAX_SESSION_CHARS, false);
    let session = if session.is_empty() { "?" } else { &session };
    let now = local_now();
    let timestamp = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        now.year, now.month, now.day, now.hour, now.minute, now.second
    );

    let mut output = String::new();
    let mut relayed = 0;
    for entry in entries[dropped..].iter().filter_map(Value::as_object) {
        let text = entry.get("msg");
        if !is_truthy(text) {
            continue;
        }
        let mut message = single_line(&value_as_py_str(text), MAX_MESSAGE_CHARS, true);
        if message.is_empty() {
            continue;
        }
        if let Some(count) = entry.get("n").and_then(Value::as_i64).filter(|n| *n > 1) {
            write!(message, " (×{})", count.min(100_000)).expect("writing to a String cannot fail");
        }
        let level = match entry.get("lv").and_then(Value::as_str).unwrap_or("") {
            level if level.eq_ignore_ascii_case("error") => "ERROR",
            level if level.eq_ignore_ascii_case("warn") => "WARNING",
            _ => "INFO",
        };
        writeln!(
            output,
            "{timestamp} [{level}] frontend [tofu-front-host]: [rid:{request_id}] [client:{session}] {message}"
        )
        .expect("writing to a String cannot fail");
        relayed += 1;
    }
    if dropped > 0 {
        let noun = if dropped == 1 { "entry" } else { "entries" };
        writeln!(
            output,
            "{timestamp} [WARNING] frontend [tofu-front-host]: [rid:{request_id}] [client:{session}] relay batch truncated: dropped {dropped} older {noun} over the {MAX_ENTRIES}-entry cap"
        )
        .expect("writing to a String cannot fail");
    }
    if output.is_empty() {
        return Ok((relayed, dropped));
    }

    append_log_bytes(log_dir, output.as_bytes())?;
    Ok((relayed, dropped))
}

#[cfg(unix)]
fn append_log_bytes(log_dir: &Path, bytes: &[u8]) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(log_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    };
    let directory = File::from(open(
        log_dir,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let mut file = File::from(openat(
        &directory,
        "frontend.log",
        OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    secure_private_log_file(&file)?;
    fs2::FileExt::lock_exclusive(&file)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    directory.sync_all()?;
    File::open(log_dir_parent(log_dir)?)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn append_log_bytes(log_dir: &Path, bytes: &[u8]) -> io::Result<()> {
    match DirBuilder::new().create(log_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let dir_meta = std::fs::symlink_metadata(log_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(io::Error::other(
            "Diagnostic log directory is not a regular directory",
        ));
    }
    let log_path = log_dir.join("frontend.log");
    // Open with write access (`GENERIC_WRITE`) rather than `append(true)`
    // (`FILE_APPEND_DATA` only): on Windows `LockFileEx` denies locking an
    // append-only handle with ERROR_ACCESS_DENIED. Seek to end AFTER acquiring
    // the exclusive lock so concurrent writers still append atomically.
    let mut file = match std::fs::symlink_metadata(&log_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&log_path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = std::fs::symlink_metadata(&log_path)?;
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(io::Error::other("Diagnostic target is not a regular file"));
                    }
                    std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(false)
                        .open(&log_path)?
                }
                Err(err) => return Err(err),
            }
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::other("Diagnostic target is not a regular file"));
            }
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(false)
                .open(&log_path)?
        }
        Err(err) => return Err(err),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Diagnostic target is not a regular file"));
    }
    fs2::FileExt::lock_exclusive(&file)?;
    file.seek(SeekFrom::End(0))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(any(unix, test))]
fn log_dir_parent(log_dir: &Path) -> io::Result<&Path> {
    match log_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Ok(parent),
        Some(_) => Ok(Path::new(".")),
        None => Err(io::Error::other("Missing log directory parent")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn log_dir_parent_resolves_single_segment_relative_dirs_to_dot() {
        assert_eq!(log_dir_parent(Path::new("logs")).unwrap(), Path::new("."));
        assert_eq!(log_dir_parent(Path::new("./logs")).unwrap(), Path::new("."));
        assert_eq!(
            log_dir_parent(Path::new("/tmp/x/logs")).unwrap(),
            Path::new("/tmp/x")
        );
        assert!(log_dir_parent(Path::new("/")).is_err());
    }

    #[test]
    fn append_writes_entries_and_syncs_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        let entries = vec![json!({"lv": "error", "msg": "browser crash", "n": 2})];
        let (relayed, dropped) = append(&log_dir, "req-1", "sess-1", &entries).unwrap();
        assert_eq!(relayed, 1);
        assert_eq!(dropped, 0);
        let second = vec![json!({"lv": "warn", "msg": "second append"})];
        let (relayed2, _) = append(&log_dir, "req-2", "sess-2", &second).unwrap();
        assert_eq!(relayed2, 1);
        let written = std::fs::read_to_string(log_dir.join("frontend.log")).unwrap();
        assert!(written.contains("[ERROR]"));
        assert!(written.contains("browser crash"));
        assert!(written.contains("×2"));
        assert!(written.contains("second append"));
        assert!(written.find("browser crash").unwrap() < written.find("second append").unwrap());
    }
}
