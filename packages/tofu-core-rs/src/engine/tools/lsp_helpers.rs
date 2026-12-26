//! Process isolation, decoupled writer framing, RFC 8089 URI percent-encoding,
//! and UTF-16 <-> char column conversion helpers for `lsp.rs`.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::{ChildStdin, Command};
use std::sync::{mpsc, Arc, Condvar, Mutex};

use serde_json::Value;

use super::super::command::{
    scrub_environment, scrubbed_child_environment, ProcessGroupReaperGuard,
};
use super::LspSharedState;

pub(super) enum LspWriteMsg {
    Frame(Vec<u8>),
    Close,
}

pub(super) fn encode_lsp_frame(msg: &Value) -> Result<Vec<u8>, String> {
    let body = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut frame = Vec::with_capacity(header.len() + body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Dedicated stdin writer loop decoupled from `read_lsp_loop` so bidirectional
/// pipe backpressure and server-initiated request replies can never deadlock.
pub(super) fn write_lsp_loop(
    mut stdin: ChildStdin,
    rx: mpsc::Receiver<LspWriteMsg>,
    state: Arc<(Mutex<LspSharedState>, Condvar)>,
) {
    while let Ok(msg) = rx.recv() {
        match msg {
            LspWriteMsg::Frame(frame) => {
                if stdin.write_all(&frame).is_err() || stdin.flush().is_err() {
                    break;
                }
            }
            LspWriteMsg::Close => break,
        }
    }
    drop(stdin);
    let (lock, cv) = &*state;
    if let Ok(mut g) = lock.lock() {
        g.closed = true;
        cv.notify_all();
    }
}

/// Build an LSP server / cold-checker `Command` with a fully cleared and
/// host-secret-scrubbed environment (`scrubbed_child_environment` + scrubbed
/// explicit toolchain overrides).
pub(super) fn build_scrubbed_lsp_command(
    bin: &Path,
    args: &[&str],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Command {
    let mut env = scrubbed_child_environment();
    for (k, v) in scrub_environment(extra_env.iter().map(|(k, v)| (k.clone(), v.clone()))) {
        env.insert(k, v);
    }
    let mut cmd = Command::new(bin);
    cmd.args(args).current_dir(cwd).env_clear().envs(env);
    cmd
}

/// Spawn `cmd` inside an isolated `setsid()` + Linux `PR_SET_PDEATHSIG(SIGKILL)`
/// process group on the process-lifetime spawner thread, returning an armed
/// [`ProcessGroupReaperGuard`] that reaps the full process group / session tree.
pub(super) fn spawn_isolated_lsp_command(cmd: Command) -> io::Result<ProcessGroupReaperGuard> {
    #[cfg(unix)]
    {
        ProcessGroupReaperGuard::spawn_isolated(cmd)
    }
    #[cfg(not(unix))]
    {
        let mut cmd = cmd;
        cmd.spawn().map(ProcessGroupReaperGuard::for_child)
    }
}

/// Encode a filesystem path as an RFC 8089 `file://` URI, percent-encoding
/// spaces, `#`, `%`, `?`, non-ASCII UTF-8 bytes, etc. while preserving `/`
/// path separators and Windows drive-letter colons (`C:`).
pub(super) fn path_to_file_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let bytes = s.as_bytes();
    let has_leading_slash = bytes.first() == Some(&b'/');
    let has_win_drive = !has_leading_slash
        && bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/');
    let mut out = String::with_capacity(s.len() + 16);
    if has_leading_slash {
        out.push_str("file://");
    } else {
        out.push_str("file:///");
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for (idx, &b) in bytes.iter().enumerate() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~')
            || (has_win_drive && idx == 1 && b == b':');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

pub(super) fn percent_decode_uri_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert a 1-based `(line, char_col)` into a 0-based LSP UTF-16 `character` offset.
pub(super) fn char_col_to_lsp_utf16(text: &str, line_1based: u64, col_1based: u64) -> u64 {
    let target_line = line_1based.saturating_sub(1);
    let target_char_idx = col_1based.saturating_sub(1);
    let Some(line_str) = text.split('\n').nth(target_line as usize) else {
        return target_char_idx;
    };
    let line_str = line_str.strip_suffix('\r').unwrap_or(line_str);
    let mut utf16 = 0u64;
    for ch in line_str.chars().take(target_char_idx as usize) {
        utf16 += ch.len_utf16() as u64;
    }
    utf16
}

/// Convert a 0-based LSP `(line, utf16_character)` into a 1-based UTF-8 char column.
pub(super) fn lsp_utf16_to_char_col(text: &str, line_0based: u64, utf16_char: u64) -> u64 {
    let Some(line_str) = text.split('\n').nth(line_0based as usize) else {
        return utf16_char + 1;
    };
    let line_str = line_str.strip_suffix('\r').unwrap_or(line_str);
    let mut seen_utf16 = 0u64;
    let mut char_col = 0u64;
    for ch in line_str.chars() {
        if seen_utf16 >= utf16_char {
            break;
        }
        seen_utf16 += ch.len_utf16() as u64;
        char_col += 1;
    }
    char_col + 1
}
