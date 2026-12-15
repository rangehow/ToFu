//! Shared helpers for pure-Rust `rootless_vm/` domain operations.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256, Sha512};

use crate::error::{OpsError, OpsResult};

pub fn py_repr_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

pub fn shlex_join<S: AsRef<str>>(parts: &[S]) -> String {
    parts
        .iter()
        .map(|p| shlex_quote(p.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, sort_json_value(v));
            }
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        _ => value.clone(),
    }
}

pub fn canonical_json_string(value: &Value) -> OpsResult<String> {
    let sorted = sort_json_value(value);
    serde_json::to_string(&sorted)
        .map_err(|e| OpsError::value_error(format!("failed to serialize canonical JSON: {e}")))
}

pub fn canonical_sha256(value: &Value) -> OpsResult<String> {
    let encoded = canonical_json_string(value)?;
    Ok(sha256_bytes(encoded.as_bytes()))
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn sha256_file(path: &Path) -> OpsResult<String> {
    let mut file = File::open(path).map_err(|e| map_io_err(e, path))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| map_io_err(e, path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn sha512_file(path: &Path) -> OpsResult<String> {
    let mut file = File::open(path).map_err(|e| map_io_err(e, path))?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| map_io_err(e, path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn verify_hex_sha256(expected: &str, label: &str) -> OpsResult<String> {
    let normalized = expected
        .strip_prefix("sha256:")
        .unwrap_or(expected)
        .to_ascii_lowercase();
    if normalized.len() != 64
        || !normalized
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(OpsError::value_error(format!(
            "{label} SHA-256 must contain exactly 64 hexadecimal digits"
        )));
    }
    Ok(normalized)
}

pub fn verify_file_sha256(path: &Path, expected: &str, label: &str) -> OpsResult<String> {
    let normalized = verify_hex_sha256(expected, label)?;
    let actual = sha256_file(path)?;
    if actual != normalized {
        return Err(OpsError::value_error(format!("{label} SHA-256 mismatch")));
    }
    Ok(normalized)
}

pub fn map_io_err(err: std::io::Error, path: &Path) -> OpsError {
    match err.kind() {
        std::io::ErrorKind::NotFound => {
            OpsError::file_not_found(format!("{}: {}", err, path.display()))
        }
        std::io::ErrorKind::PermissionDenied => {
            OpsError::permission_error(format!("{}: {}", err, path.display()))
        }
        std::io::ErrorKind::AlreadyExists => {
            OpsError::file_exists(format!("{}: {}", err, path.display()))
        }
        _ => OpsError::os_error(format!("{}: {}", err, path.display())),
    }
}

pub fn expand_user(raw: &str, home: Option<&str>) -> PathBuf {
    if raw == "~" {
        if let Some(h) = home {
            return PathBuf::from(h);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = home {
            return PathBuf::from(h).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Normalize a POSIX path string like Python's `str(PurePosixPath(s))` / `Path(s)`.
/// Note: preserves `..` components so callers can explicitly reject them.
pub fn normalize_posix_lexical(raw: &str) -> String {
    if raw.is_empty() {
        return ".".to_string();
    }
    let bytes = raw.as_bytes();
    let double_slash_root = bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1] == b'/'
        && (bytes.len() == 2 || bytes[2] != b'/');
    let is_abs = bytes[0] == b'/';
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if is_abs {
        let prefix = if double_slash_root { "//" } else { "/" };
        if parts.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Resolve a path non-strictly (mirrors Python's `Path(p).resolve(strict=False)`).
pub fn resolve_non_strict(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !current.exists() {
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
            if !current.pop() {
                break;
            }
        } else {
            break;
        }
    }
    let mut base = fs::canonicalize(&current).unwrap_or(current);
    for seg in tail.into_iter().rev() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            base.pop();
        } else {
            base.push(seg);
        }
    }
    base
}

pub fn make_absolute(path: &Path, cwd: Option<&str>) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(c) = cwd {
        PathBuf::from(c).join(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

pub fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

pub fn mkdir_p_mode(path: &Path, _mode: u32) -> OpsResult<()> {
    let mut missing = Vec::new();
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        missing.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    for dir in missing.into_iter().rev() {
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(_mode);
        let res = builder.create(&dir);
        if let Err(err) = res {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(map_io_err(err, &dir));
            }
        }
    }
    Ok(())
}

pub fn checked_regular_file(raw: &str, home: Option<&str>, label: &str) -> OpsResult<PathBuf> {
    let expanded = expand_user(raw, home);
    let resolved = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
    if !meta.is_file() {
        return Err(OpsError::value_error(format!(
            "{label} must be a regular file: {}",
            resolved.display()
        )));
    }
    Ok(resolved)
}

pub fn check_existing_private_dir(
    raw: &str,
    home: Option<&str>,
    euid: Option<u32>,
    label: &str,
    symlink_msg: Option<&str>,
    perm_msg: Option<&str>,
) -> OpsResult<PathBuf> {
    let expanded = expand_user(raw, home);
    if let Ok(lmeta) = fs::symlink_metadata(&expanded) {
        if lmeta.file_type().is_symlink() {
            let msg = symlink_msg.map(|m| m.to_string()).unwrap_or_else(|| {
                format!(
                    "{label} must not be a symbolic link: {}",
                    expanded.display()
                )
            });
            return Err(OpsError::value_error(msg));
        }
    }
    let resolved = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
    if !meta.is_dir() {
        if let Some(pmsg) = perm_msg {
            return Err(OpsError::permission_error(pmsg));
        }
        return Err(OpsError::value_error(format!(
            "{label} must be a directory: {}",
            resolved.display()
        )));
    }
    #[cfg(unix)]
    {
        let bad_uid = euid.is_some_and(|u| meta.uid() != u);
        let bad_mode = (meta.mode() & 0o077) != 0;
        if bad_uid || bad_mode {
            let msg = perm_msg.map(|m| m.to_string()).unwrap_or_else(|| {
                format!(
                    "{label} must not be group/world accessible: {}",
                    resolved.display()
                )
            });
            return Err(OpsError::permission_error(msg));
        }
    }
    #[cfg(not(unix))]
    let _ = euid;
    Ok(resolved)
}

pub fn atomic_write_private_bytes(
    path: &Path,
    bytes: &[u8],
    fsync_file: bool,
    suffix_token: Option<&str>,
) -> OpsResult<()> {
    if let Some(parent) = path.parent() {
        mkdir_p_mode(parent, 0o700)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OpsError::value_error(format!("invalid file path: {}", path.display())))?;
    let temp_name = match suffix_token {
        Some(tok) => format!(".{file_name}.{tok}.partial"),
        None => format!(".{file_name}.partial"),
    };
    let temporary = path.with_file_name(temp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(&temporary)
        .map_err(|e| map_io_err(e, &temporary))?;
    if let Err(err) = file.write_all(bytes) {
        let _ = fs::remove_file(&temporary);
        return Err(map_io_err(err, &temporary));
    }
    if let Err(err) = file.flush() {
        let _ = fs::remove_file(&temporary);
        return Err(map_io_err(err, &temporary));
    }
    if fsync_file {
        if let Err(err) = file.sync_all() {
            let _ = fs::remove_file(&temporary);
            return Err(map_io_err(err, &temporary));
        }
    }
    drop(file);
    #[cfg(unix)]
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
        .map_err(|e| map_io_err(e, &temporary))?;
    fs::rename(&temporary, path).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        map_io_err(e, path)
    })?;
    Ok(())
}

pub fn atomic_write_private_json(
    path: &Path,
    value: &Value,
    sort_keys: bool,
    fsync_file: bool,
) -> OpsResult<()> {
    let to_write = if sort_keys {
        sort_json_value(value)
    } else {
        value.clone()
    };
    let mut rendered = serde_json::to_string_pretty(&to_write)
        .map_err(|e| OpsError::value_error(format!("JSON encode failed: {e}")))?;
    rendered.push('\n');
    atomic_write_private_bytes(path, rendered.as_bytes(), fsync_file, None)
}

pub fn req_str<'a>(payload: &'a Value, key: &str) -> OpsResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error(format!("missing string field '{key}'")))
}

pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload
        .get(key)
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
}

pub fn opt_u32(payload: &Value, key: &str) -> Option<u32> {
    opt_i64(payload, key).and_then(|v| u32::try_from(v).ok())
}

pub fn opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload
        .get(key)
        .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-rvm-common-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).expect("create tempdir");
            Self(dir)
        }
    }

    impl Drop for ScopedDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn shlex_quote_join_and_py_repr_handle_metacharacters_and_controls() {
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(
            shlex_quote("plain_path-1.0/a:b=c@d+e%f,g"),
            "plain_path-1.0/a:b=c@d+e%f,g"
        );
        assert_eq!(shlex_quote("hello world"), "'hello world'");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(shlex_quote("$(rm -rf /)"), "'$(rm -rf /)'");
        assert_eq!(
            shlex_join(&["qemu-system-x86_64", "-name", "a b", "o'clock"]),
            "qemu-system-x86_64 -name 'a b' 'o'\"'\"'clock'"
        );

        assert_eq!(py_repr_str("hello"), "'hello'");
        assert_eq!(py_repr_str("it's"), "\"it's\"");
        assert_eq!(py_repr_str("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(
            py_repr_str("a\\b\n\r\t\x01\x7f"),
            "'a\\\\b\\n\\r\\t\\x01\\x7f'"
        );
    }

    #[test]
    fn canonical_json_and_sha256_digests_are_key_order_invariant_and_verified() {
        let a = json!({"b": 1, "a": [{"y": 2, "x": 3}]});
        let b = json!({"a": [{"x": 3, "y": 2}], "b": 1});
        assert_eq!(
            canonical_json_string(&a).unwrap(),
            r#"{"a":[{"x":3,"y":2}],"b":1}"#
        );
        assert_eq!(canonical_sha256(&a).unwrap(), canonical_sha256(&b).unwrap());

        let abc_sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_bytes(b"abc"), abc_sha256);
        assert_eq!(
            verify_hex_sha256(&format!("sha256:{}", abc_sha256.to_uppercase()), "image").unwrap(),
            abc_sha256
        );
        let bad_hex = verify_hex_sha256("sha256:short", "image").expect_err("short sha256");
        assert_eq!(bad_hex.error_type, "ValueError");
        assert_eq!(
            bad_hex.message,
            "image SHA-256 must contain exactly 64 hexadecimal digits"
        );

        let dir = ScopedDir::new("digest");
        let file = dir.0.join("sample.bin");
        atomic_write_private_bytes(&file, b"abc", false, Some("tok")).expect("atomic write");
        assert_eq!(sha256_file(&file).unwrap(), abc_sha256);
        assert_eq!(sha512_file(&file).unwrap().len(), 128);
        assert_eq!(
            verify_file_sha256(&file, abc_sha256, "artifact").unwrap(),
            abc_sha256
        );
        let mismatch =
            verify_file_sha256(&file, &"0".repeat(64), "artifact").expect_err("digest mismatch");
        assert_eq!(mismatch.error_type, "ValueError");
        assert_eq!(mismatch.message, "artifact SHA-256 mismatch");

        let json_path = dir.0.join("nested").join("receipt.json");
        atomic_write_private_json(&json_path, &a, true, false).expect("atomic json write");
        let content = fs::read_to_string(&json_path).unwrap();
        assert!(content.ends_with('\n'));
        assert!(content.find("\"a\"").unwrap() < content.find("\"b\"").unwrap());
        #[cfg(unix)]
        {
            let mode = fs::metadata(&json_path).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn posix_normalization_private_dir_and_regular_file_checks_enforce_security_bounds() {
        assert_eq!(normalize_posix_lexical(""), ".");
        assert_eq!(normalize_posix_lexical("///a/./b//"), "/a/b");
        assert_eq!(normalize_posix_lexical("//server/share"), "//server/share");
        assert_eq!(normalize_posix_lexical("a/../b"), "a/../b");
        assert!(has_parent_dir(Path::new("/a/../b")));
        assert!(!has_parent_dir(Path::new("/a/b")));

        assert_eq!(expand_user("~", Some("/h")), PathBuf::from("/h"));
        assert_eq!(expand_user("~/x", Some("/h")), PathBuf::from("/h/x"));
        assert_eq!(
            make_absolute(Path::new("rel"), Some("/base")),
            PathBuf::from("/base/rel")
        );

        let dir = ScopedDir::new("sec");
        let priv_dir = dir.0.join("priv");
        mkdir_p_mode(&priv_dir, 0o700).expect("mkdir 0700");
        #[cfg(unix)]
        {
            let uid = fs::metadata(&priv_dir).unwrap().uid();

            let checked = check_existing_private_dir(
                &priv_dir.to_string_lossy(),
                None,
                Some(uid),
                "root",
                None,
                None,
            )
            .expect("private dir valid");
            assert_eq!(checked, fs::canonicalize(&priv_dir).unwrap());

            // Symlink rejected.
            let link = dir.0.join("link");
            symlink(&priv_dir, &link).unwrap();
            let sym_err = check_existing_private_dir(
                &link.to_string_lossy(),
                None,
                Some(uid),
                "root",
                None,
                None,
            )
            .expect_err("symlink refused");
            assert_eq!(sym_err.error_type, "ValueError");
            assert!(sym_err.message.contains("must not be a symbolic link"));

            // Wrong owner or group-accessible permissions rejected.
            let uid_err = check_existing_private_dir(
                &priv_dir.to_string_lossy(),
                None,
                Some(uid.wrapping_add(1)),
                "root",
                None,
                None,
            )
            .expect_err("wrong uid refused");
            assert_eq!(uid_err.error_type, "PermissionError");

            fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let mode_err = check_existing_private_dir(
                &priv_dir.to_string_lossy(),
                None,
                Some(uid),
                "root",
                None,
                None,
            )
            .expect_err("0755 dir refused");
            assert_eq!(mode_err.error_type, "PermissionError");
        }

        // Regular file vs directory check.
        let reg = dir.0.join("regular.txt");
        fs::write(&reg, b"ok").unwrap();
        assert_eq!(
            checked_regular_file(&reg.to_string_lossy(), None, "cfg").unwrap(),
            fs::canonicalize(&reg).unwrap()
        );
        let not_file = checked_regular_file(&dir.0.to_string_lossy(), None, "cfg")
            .expect_err("dir is not regular file");
        assert_eq!(not_file.error_type, "ValueError");
        assert!(not_file.message.contains("must be a regular file"));

        // Payload extractors reject booleans for numeric fields.
        let payload = json!({"s": "ok", "b": true, "i": 5, "f": 2.5});
        assert_eq!(req_str(&payload, "s").unwrap(), "ok");
        assert_eq!(
            req_str(&payload, "missing").unwrap_err().message,
            "missing string field 'missing'"
        );
        assert_eq!(opt_i64(&payload, "b"), None);
        assert_eq!(opt_i64(&payload, "i"), Some(5));
        assert_eq!(opt_u32(&payload, "i"), Some(5));
        assert_eq!(opt_f64(&payload, "b"), None);
        assert_eq!(opt_f64(&payload, "f"), Some(2.5));
        assert!(opt_bool(&payload, "b", false));
        assert!(!opt_bool(&payload, "missing", false));
        assert_eq!(
            resolve_non_strict(&dir.0.join("missing/nested/leaf")),
            fs::canonicalize(&dir.0)
                .unwrap()
                .join("missing/nested/leaf")
        );
    }
}
