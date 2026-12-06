//! Format a bounded browser relay burst and acknowledge its durable append.

use crate::routes::{local_now, memory::value_as_py_str};
use rustix::fs::{open, openat, Mode, OFlags};
use serde_json::Value;
use std::fmt::Write as _;
use std::fs::{DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use tofu_browser::network_evidence::redact_text;
use tofu_server_platform::logging_pkg::{is_truthy, secure_private_log_file};

const MAX_ENTRIES: usize = 200;
const MAX_MESSAGE_CHARS: usize = 1_000;
const MAX_SESSION_CHARS: usize = 16;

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
    file.write_all(output.as_bytes())?;
    file.sync_all()?;
    directory.sync_all()?;
    let parent = log_dir
        .parent()
        .ok_or_else(|| io::Error::other("Missing log directory parent"))?;
    File::open(parent)?.sync_all()?;
    Ok((relayed, dropped))
}
