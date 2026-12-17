//! JSON stores shared with the Python owners.
//!
//! The manager state file is read and written by both managers during the
//! transition, so the writer reproduces `json.dump(indent=2, sort_keys=True,
//! ensure_ascii=False)` plus a trailing newline under the `<path>.lock` file
//! lock that `lib.json_store` writers and readers share. A missing store is
//! decided under that lock (docs/DEFENSIVE_PATTERNS.md, "A missing store is
//! decided under its writers' lock").

use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub type Object = Map<String, Value>;

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Holds `<path>.lock`; an unopenable lock or a filesystem without advisory
/// locks degrades to no lock, as in `json_store`.
struct StoreLock {
    _file: Option<File>,
}

impl StoreLock {
    fn acquire(path: &Path, exclusive: bool) -> StoreLock {
        let lock = lock_path(path);
        #[cfg(not(unix))]
        {
            if fs::symlink_metadata(&lock).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return StoreLock { _file: None };
            }
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        options
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        if exclusive {
            options.create(true);
        }
        let Ok(file) = options.open(&lock) else {
            return StoreLock { _file: None };
        };
        if !file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
            return StoreLock { _file: None };
        }
        #[cfg(unix)]
        {
            let operation = if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            unsafe {
                libc::flock(file.as_raw_fd(), operation);
            }
        }
        #[cfg(windows)]
        {
            let _ = crate::win32::lock_file(&file, exclusive, false);
        }
        StoreLock { _file: Some(file) }
    }
}

#[cfg(windows)]
impl Drop for StoreLock {
    fn drop(&mut self) {
        if let Some(ref file) = self._file {
            let _ = crate::win32::unlock_file(file);
        }
    }
}

#[cfg(not(unix))]
const SYMLINK_REFUSED_MESSAGE: &str = "refusing to follow symlink";
/// Matches `packages/tofu-project/src/git_landing_engine.rs` temp allocation bound.
const TEMP_CREATE_ATTEMPTS: u32 = 64;
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when `error` came from refusing a symlink during `open`.
pub(crate) fn is_symlink_open_error(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        error.kind() == io::ErrorKind::InvalidInput && error.to_string() == SYMLINK_REFUSED_MESSAGE
    }
}

/// Open `path` once without following a final symlink or blocking on a FIFO,
/// verify via `fstat` that it is a regular file within `max_bytes`, and return
/// its bytes alongside the still-open descriptor and its `fstat` metadata.
pub(crate) fn read_regular_nofollow_bounded_file(
    path: &Path,
    max_bytes: u64,
) -> io::Result<(Vec<u8>, File, fs::Metadata)> {
    #[cfg(not(unix))]
    {
        if fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                SYMLINK_REFUSED_MESSAGE,
            ));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if metadata.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok((bytes, file, metadata))
}

/// Read `path` via [`read_regular_nofollow_bounded_file`], discarding the handle.
pub(crate) fn read_regular_nofollow_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    read_regular_nofollow_bounded_file(path, max_bytes).map(|(bytes, _, _)| bytes)
}

fn create_unique_temp_file_from(
    parent: &Path,
    prefix: &str,
    #[cfg_attr(not(unix), allow(unused_variables))] mode: u32,
    counter: &AtomicU64,
) -> io::Result<(File, PathBuf)> {
    let pid = std::process::id();
    for _ in 0..TEMP_CREATE_ATTEMPTS {
        let seq = counter.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{prefix}.{pid}.{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match options.open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary file",
    ))
}

/// Create a brand-new temporary file in `parent` using `create_new(true)` (and
/// `O_NOFOLLOW | O_CLOEXEC` on Unix). Callers must remove the returned path only
/// after this helper returns `Ok`, so collisions never unlink existing entries.
pub(crate) fn create_unique_temp_file(
    parent: &Path,
    prefix: &str,
    mode: u32,
) -> io::Result<(File, PathBuf)> {
    create_unique_temp_file_from(parent, prefix, mode, &TEMP_FILE_SEQ)
}

pub enum ReadOutcome {
    Present(Object),
    Missing,
}

fn read_present(path: &Path) -> io::Result<ReadOutcome> {
    match read_regular_nofollow_bounded(path, crate::child::MAX_LOG_BYTES) {
        Ok(bytes) => Ok(ReadOutcome::Present(
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(map)) => map,
                _ => Object::new(),
            },
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ReadOutcome::Missing),
        Err(_) => Ok(ReadOutcome::Present(Object::new())),
    }
}

/// `server_manager._read_json`: `{}` for absent, unreadable or non-object.
pub fn read_object(path: &Path) -> Object {
    if let Ok(ReadOutcome::Present(map)) = read_present(path) {
        return map;
    }
    let _lock = StoreLock::acquire(path, false);
    match read_present(path) {
        Ok(ReadOutcome::Present(map)) => map,
        _ => Object::new(),
    }
}

fn write_json_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        fs::create_dir_all(dir)?;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _lock = StoreLock::acquire(path, true);
    let (mut file, temporary) =
        create_unique_temp_file(parent.unwrap_or_else(|| Path::new(".")), &name, mode)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// `server_manager._atomic_json`.
pub fn write_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let mut text = python_pretty(value);
    text.push('\n');
    write_json_atomic(path, text.as_bytes(), 0o644)
}

/// A private (0600) atomic JSON write, as `lib.json_store.write_json_atomic(mode=0o600)`.
pub fn write_private_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let text = python_pretty(value);
    write_json_atomic(path, text.as_bytes(), 0o600)
}

fn escape_into(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn number_into(out: &mut String, number: &serde_json::Number) {
    if let Some(float) = number.as_f64().filter(|_| number.is_f64()) {
        if float.is_finite() && float == float.trunc() && float.abs() < 1e16 {
            out.push_str(&format!("{:.1}", float));
            return;
        }
    }
    out.push_str(&number.to_string());
}

fn pretty_into(out: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => number_into(out, number),
        Value::String(text) => escape_into(out, text),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&"  ".repeat(depth + 1));
                pretty_into(out, item, depth + 1);
            }
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&"  ".repeat(depth + 1));
                escape_into(out, key);
                out.push_str(": ");
                pretty_into(out, &map[*key], depth + 1);
            }
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
            out.push('}');
        }
    }
}

/// `json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False)`.
pub fn python_pretty(value: &Value) -> String {
    let mut out = String::new();
    pretty_into(&mut out, value, 0);
    out
}

/// `json.dumps(value, sort_keys=True)` compact form with Python separators,
/// used where a digest or configuration fence compares serialized state.
pub fn python_compact_sorted(value: &Value) -> String {
    let mut out = String::new();
    compact_into(&mut out, value);
    out
}

fn compact_into(out: &mut String, value: &Value) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                compact_into(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                escape_into(out, key);
                out.push_str(": ");
                compact_into(out, &map[*key]);
            }
            out.push('}');
        }
        other => pretty_into(out, other, 0),
    }
}

/// Typed accessors over a Python-shaped object.
pub trait ObjectExt {
    fn str_of(&self, key: &str) -> &str;
    fn f64_of(&self, key: &str) -> f64;
    fn i64_of(&self, key: &str) -> Option<i64>;
    fn obj_of(&self, key: &str) -> Object;
    fn truthy(&self, key: &str) -> bool;
}

pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

impl ObjectExt for Object {
    fn str_of(&self, key: &str) -> &str {
        self.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn f64_of(&self, key: &str) -> f64 {
        match self.get(key) {
            Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
            Some(Value::String(text)) => text.trim().parse().unwrap_or(0.0),
            _ => 0.0,
        }
    }

    fn i64_of(&self, key: &str) -> Option<i64> {
        match self.get(key) {
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        }
    }

    fn obj_of(&self, key: &str) -> Object {
        match self.get(key) {
            Some(Value::Object(map)) => map.clone(),
            _ => Object::new(),
        }
    }

    fn truthy(&self, key: &str) -> bool {
        truthy(self.get(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pretty_matches_python_json_dump() {
        let value = json!({"b": [1, 2.5, {}], "a": {"z": null, "y": "é\n"}, "c": [], "d": 0.0, "e": 1700000000.0});
        let expected = "{\n  \"a\": {\n    \"y\": \"é\\n\",\n    \"z\": null\n  },\n  \"b\": [\n    1,\n    2.5,\n    {}\n  ],\n  \"c\": [],\n  \"d\": 0.0,\n  \"e\": 1700000000.0\n}";
        assert_eq!(python_pretty(&value), expected);
    }

    #[test]
    fn compact_matches_python_sort_keys_dumps() {
        let value =
            json!({"pid": 5, "desired": "running", "serverArgs": ["--port", "1"], "serverEnv": {}});
        assert_eq!(
            python_compact_sorted(&value),
            "{\"desired\": \"running\", \"pid\": 5, \"serverArgs\": [\"--port\", \"1\"], \"serverEnv\": {}}"
        );
    }

    #[test]
    fn atomic_write_round_trips_and_missing_reads_empty() {
        let directory =
            std::env::temp_dir().join(format!("tofu-manager-json-{}", std::process::id()));
        let path = directory.join("state.json");
        assert!(read_object(&path).is_empty());
        write_atomic(&path, &json!({"version": 1})).unwrap();
        assert_eq!(read_object(&path).i64_of("version"), Some(1));
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
    }

    #[cfg(unix)]
    fn run_without_blocking<T, F>(fifo: &Path, work: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(err) => {
                let _ = OpenOptions::new().write(true).open(fifo);
                let _ = handle.join();
                panic!("operation blocked on FIFO {}: {err}", fifo.display());
            }
        }
    }

    #[cfg(unix)]
    fn test_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tofu-manager-json-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn store_lock_rejects_symlink_and_fifo_without_blocking() {
        let dir = test_dir("store-lock");
        let target = dir.join("store.json");
        let lock = lock_path(&target);
        let victim = dir.join("victim.lock");

        std::os::unix::fs::symlink(&victim, &lock).unwrap();
        assert!(StoreLock::acquire(&target, false)._file.is_none());
        assert!(StoreLock::acquire(&target, true)._file.is_none());
        assert!(!victim.exists(), "symlink lock must not create target");

        let existing_victim = dir.join("existing-victim.lock");
        fs::write(&existing_victim, b"keep").unwrap();
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&existing_victim, &lock).unwrap();
        assert!(StoreLock::acquire(&target, false)._file.is_none());
        assert!(StoreLock::acquire(&target, true)._file.is_none());
        assert_eq!(fs::read(&existing_victim).unwrap(), b"keep");
        fs::remove_file(&lock).unwrap();

        make_fifo(&lock);
        let fifo_shared = target.clone();
        assert!(
            run_without_blocking(&lock, move || StoreLock::acquire(&fifo_shared, false)._file)
                .is_none()
        );
        let fifo_excl = target.clone();
        assert!(
            run_without_blocking(&lock, move || StoreLock::acquire(&fifo_excl, true)._file)
                .is_none()
        );
        fs::remove_file(&lock).unwrap();

        let acquired = StoreLock::acquire(&target, true);
        assert!(acquired._file.is_some());
        drop(acquired);
        assert!(StoreLock::acquire(&target, false)._file.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_and_private_do_not_follow_predictable_temp_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_dir("atomic-symlink");
        let pid = std::process::id();

        let public_victim = dir.join("public-victim");
        fs::write(&public_victim, "untouched-public").unwrap();
        let public_target = dir.join("state.json");
        let public_plain_tmp = dir.join(format!("state.json.{pid}.tmp"));
        let public_dot_tmp = dir.join(format!(".state.json.{pid}.tmp"));
        std::os::unix::fs::symlink(&public_victim, &public_plain_tmp).unwrap();
        std::os::unix::fs::symlink(&public_victim, &public_dot_tmp).unwrap();

        write_atomic(&public_target, &json!({"k": "v1"})).unwrap();
        assert_eq!(
            fs::read_to_string(&public_victim).unwrap(),
            "untouched-public"
        );
        assert!(fs::symlink_metadata(&public_plain_tmp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&public_dot_tmp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(&public_target).unwrap(),
            format!("{}\n", python_pretty(&json!({"k": "v1"})))
        );
        let public_mode = fs::symlink_metadata(&public_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(public_mode & 0o133, 0);
        write_atomic(&public_target, &json!({"k": "v2"})).unwrap();
        assert_eq!(read_object(&public_target).str_of("k"), "v2");

        let private_victim = dir.join("private-victim");
        fs::write(&private_victim, "untouched-private").unwrap();
        let private_target = dir.join("secret.json");
        let private_plain_tmp = dir.join(format!("secret.json.{pid}.tmp"));
        let private_dot_tmp = dir.join(format!(".secret.json.{pid}.tmp"));
        std::os::unix::fs::symlink(&private_victim, &private_plain_tmp).unwrap();
        std::os::unix::fs::symlink(&private_victim, &private_dot_tmp).unwrap();

        write_private_atomic(&private_target, &json!({"secret": 1})).unwrap();
        assert_eq!(
            fs::read_to_string(&private_victim).unwrap(),
            "untouched-private"
        );
        assert!(fs::symlink_metadata(&private_plain_tmp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&private_dot_tmp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(&private_target).unwrap(),
            python_pretty(&json!({"secret": 1}))
        );
        let private_mode = fs::symlink_metadata(&private_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(private_mode, 0o600);
        write_private_atomic(&private_target, &json!({"secret": 2})).unwrap();
        assert_eq!(read_object(&private_target).i64_of("secret"), Some(2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_object_rejects_symlink_fifo_and_oversized() {
        let dir = test_dir("read-object");
        let real = dir.join("real.json");
        fs::write(&real, "{\"ok\":true}").unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_object(&link).is_empty());

        let fifo = dir.join("pipe.json");
        make_fifo(&fifo);
        let fifo_arg = fifo.clone();
        assert!(run_without_blocking(&fifo, move || read_object(&fifo_arg)).is_empty());

        let oversized = dir.join("big.json");
        let payload = b"{\"ok\":true}";
        let mut buf = vec![b' '; (crate::child::MAX_LOG_BYTES as usize) + 1 - payload.len()];
        buf.extend_from_slice(payload);
        fs::write(&oversized, &buf).unwrap();
        assert!(read_object(&oversized).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_nofollow_bounded_enforces_type_and_size() {
        let dir = test_dir("bounded-read");
        let exact = dir.join("exact.bin");
        fs::write(&exact, b"abcd").unwrap();
        assert_eq!(read_regular_nofollow_bounded(&exact, 4).unwrap(), b"abcd");

        let too_big = dir.join("too-big.bin");
        fs::write(&too_big, b"abcde").unwrap();
        let err = read_regular_nofollow_bounded(&too_big, 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let link = dir.join("link.bin");
        std::os::unix::fs::symlink(&exact, &link).unwrap();
        let err = read_regular_nofollow_bounded(&link, 16).unwrap_err();
        assert!(is_symlink_open_error(&err), "unexpected error: {err:?}");

        let subdir = dir.join("subdir");
        fs::create_dir(&subdir).unwrap();
        let err = read_regular_nofollow_bounded(&subdir, 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let fifo = dir.join("pipe.bin");
        make_fifo(&fifo);
        let fifo_arg = fifo.clone();
        let err = run_without_blocking(&fifo, move || read_regular_nofollow_bounded(&fifo_arg, 16))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let missing = dir.join("missing.bin");
        assert_eq!(
            read_regular_nofollow_bounded(&missing, 16)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn create_unique_temp_file_skips_collisions_and_preserves_entries_on_exhaustion() {
        let dir = test_dir("temp-collision");
        let pid = std::process::id();
        let victim = dir.join("victim");
        fs::write(&victim, "keep").unwrap();

        let seq0 = dir.join(format!(".item.{pid}.0.tmp"));
        std::os::unix::fs::symlink(&victim, &seq0).unwrap();
        let counter = AtomicU64::new(0);
        let (file, created) = create_unique_temp_file_from(&dir, "item", 0o600, &counter).unwrap();
        drop(file);
        assert_eq!(created, dir.join(format!(".item.{pid}.1.tmp")));
        assert!(fs::symlink_metadata(&seq0)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");

        let full_dir = test_dir("temp-exhaustion");
        for i in 0..TEMP_CREATE_ATTEMPTS {
            let slot = full_dir.join(format!(".item.{pid}.{i}.tmp"));
            std::os::unix::fs::symlink(&victim, &slot).unwrap();
        }
        let counter = AtomicU64::new(0);
        let err = create_unique_temp_file_from(&full_dir, "item", 0o600, &counter).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        for i in 0..TEMP_CREATE_ATTEMPTS {
            let slot = full_dir.join(format!(".item.{pid}.{i}.tmp"));
            assert!(fs::symlink_metadata(&slot)
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&full_dir);
    }
}
