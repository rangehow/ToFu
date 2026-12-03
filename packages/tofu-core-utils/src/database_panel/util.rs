//! Shared helpers for the pure-Rust `database_panel` domain.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use crate::error::CoreUtilsError;

/// Construct a typed `SwitchError` that reconstructs with `.code` in Python.
pub(crate) fn switch_error(code: &str, message: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("SwitchError", message).with_code(code)
}

/// Construct a typed `BackupError` that reconstructs with `.code` in Python.
pub(crate) fn backup_error(code: &str, message: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("BackupError", message).with_code(code)
}

/// Extract an optional string field from a JSON payload object.
pub(crate) fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// Extract an optional boolean field from a JSON payload object.
pub(crate) fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

/// Extract an optional `f64` field from a JSON payload object.
pub(crate) fn opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(Value::as_f64)
}

/// Python-compatible truthiness check for an optional JSON value.
pub(crate) fn json_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else {
                n.as_f64().is_some_and(|f| f != 0.0)
            }
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Python-compatible `str(value)` conversion for JSON values.
pub(crate) fn json_to_py_str(val: &Value) -> String {
    match val {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python-compatible `str(value or '')`.
pub(crate) fn json_str_or_empty(val: Option<&Value>) -> String {
    if !json_truthy(val) {
        return String::new();
    }
    val.map_or_else(String::new, json_to_py_str)
}

/// Parse a JSON value into `f64` matching Python `float(v)`.
pub(crate) fn json_as_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Parse a JSON value into `i64` matching Python `int(v)` for numeric/string/bool values.
pub(crate) fn json_as_i64(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Truncate to at most `max_chars` Unicode scalar values from the start (Python `s[:max_chars]`).
pub(crate) fn truncate_prefix_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Return at most the last `max_chars` Unicode scalar values (Python `s[-max_chars:]`).
pub(crate) fn tail_chars(s: &str, max_chars: usize) -> String {
    let mut chars: Vec<char> = s.chars().rev().take(max_chars).collect();
    chars.reverse();
    chars.into_iter().collect()
}

/// Format an unsigned integer with comma thousands separators (Python `f'{n:,}'`).
pub(crate) fn format_with_commas(n: u64) -> String {
    let digits = n.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        out.push(ch);
        let remaining = len - idx - 1;
        if remaining > 0 && remaining % 3 == 0 {
            out.push(',');
        }
    }
    out
}

/// Format a string matching Python's `repr(s)` for single/double-quoted diagnostics.
pub(crate) fn py_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xFF {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xFFFF {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Expand leading `~` or `~/...` against an explicit home directory.
pub(crate) fn expand_tilde(raw: &str, home_dir: Option<&str>) -> PathBuf {
    if let Some(home) = home_dir.map(str::trim).filter(|h| !h.is_empty()) {
        if raw == "~" {
            return PathBuf::from(home);
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return Path::new(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Resolve a path similarly to Python's `Path.resolve()` (canonicalizing the longest existing prefix).
pub(crate) fn resolve_path_like_python(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = abs.as_path();
    let base = loop {
        if let Ok(canon) = fs::canonicalize(cursor) {
            break canon;
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) => {
                suffix.push(name.to_os_string());
                cursor = parent;
            }
            _ => break cursor.to_path_buf(),
        }
    };
    let mut resolved = base;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    normalize_lexical(&resolved)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Best-effort `fsync` on a directory path (ignores errors on unsupported mounts).
pub(crate) fn fsync_dir_best_effort(path: &Path) {
    if let Ok(file) = File::open(path) {
        let _ = file.sync_all();
    }
}

/// Create directory tree with mode `0o700` on Unix (`exist_ok=True`).
pub(crate) fn create_dir_private_all(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

/// Atomically write JSON to `path` with mode `0o600` (tmp file -> fsync -> rename).
pub(crate) fn write_json_atomic_private(path: &Path, value: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    create_dir_private_all(parent)?;
    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("panel");
    let tmp_path = parent.join(format!(
        ".{stem}.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let payload =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let write_result = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Captured output from a bounded subprocess execution.
pub(crate) struct CmdOutput {
    pub(crate) returncode: i64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Run a child command with concurrent stdout/stderr draining and a bounded timeout.
pub(crate) fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout_s: f64,
) -> io::Result<CmdOutput> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let safe_timeout = if timeout_s.is_finite() && timeout_s >= 0.0 {
        timeout_s
    } else {
        300.0
    };
    let deadline = Instant::now() + Duration::from_secs_f64(safe_timeout);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("command {program} timed out after {safe_timeout}s"),
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    let returncode = status.code().map_or(-1, i64::from);
    Ok(CmdOutput {
        returncode,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_format_with_commas() {
        assert_eq!(format_with_commas(0), "0");
        assert_eq!(format_with_commas(4), "4");
        assert_eq!(format_with_commas(999), "999");
        assert_eq!(format_with_commas(1_000), "1,000");
        assert_eq!(format_with_commas(12_345), "12,345");
        assert_eq!(format_with_commas(1_234_567), "1,234,567");
    }

    #[test]
    fn test_py_repr_str() {
        assert_eq!(py_repr_str("postgres"), "'postgres'");
        assert_eq!(py_repr_str("a'b"), "\"a'b\"");
        assert_eq!(py_repr_str("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr_str("line\n2"), "'line\\n2'");
    }

    #[test]
    fn test_json_truthy_and_unicode_slicing() {
        assert!(!json_truthy(None));
        assert!(!json_truthy(Some(&json!(null))));
        assert!(!json_truthy(Some(&json!(false))));
        assert!(!json_truthy(Some(&json!(0))));
        assert!(!json_truthy(Some(&json!(0.0))));
        assert!(!json_truthy(Some(&json!(""))));
        assert!(!json_truthy(Some(&json!([]))));
        assert!(!json_truthy(Some(&json!({}))));
        assert!(json_truthy(Some(&json!(true))));
        assert!(json_truthy(Some(&json!(1))));
        assert!(json_truthy(Some(&json!("ok"))));
        assert_eq!(truncate_prefix_chars("数据库测试", 3), "数据库");
        assert_eq!(tail_chars("数据库测试", 2), "测试");
    }

    #[test]
    fn test_expand_tilde() {
        assert_eq!(expand_tilde("~", Some("/home/u")), PathBuf::from("/home/u"));
        assert_eq!(
            expand_tilde("~/backups", Some("/home/u")),
            PathBuf::from("/home/u/backups")
        );
        assert_eq!(
            expand_tilde("/abs/dir", Some("/home/u")),
            PathBuf::from("/abs/dir")
        );
    }
}
