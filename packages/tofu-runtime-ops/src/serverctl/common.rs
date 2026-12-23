//! Shared pure-Rust helpers for `packages/tofu-manager/src/` operations.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{OpsError, OpsResult};

pub use tofu_contracts::py_compat::sort_json_value;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub fn str_field<'a>(payload: &'a Value, key: &str) -> OpsResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error(format!("missing string field: {key}")))
}

pub fn opt_str_field<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub fn bool_field(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn i64_field(payload: &Value, key: &str, default: i64) -> i64 {
    payload
        .get(key)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(default)
}

pub fn f64_field(payload: &Value, key: &str, default: f64) -> f64 {
    payload
        .get(key)
        .and_then(|v| {
            v.as_f64()
                .filter(|f| f.is_finite())
                .or_else(|| v.as_i64().map(|n| n as f64))
                .or_else(|| {
                    v.as_str()
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|f| f.is_finite())
                })
        })
        .unwrap_or(default)
}

pub fn str_vec_field(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn str_map_field(payload: &Value, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            } else if !v.is_null() {
                out.insert(k.clone(), v.to_string());
            }
        }
    }
    out
}

pub fn unix_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn unix_now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

pub fn current_uid() -> u32 {
    if let Ok(text) = fs::read_to_string("/proc/self/status") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Ok(uid) = tok.parse::<u32>() {
                        return uid;
                    }
                }
            }
        }
    }
    0
}

pub fn payload_uid(payload: &Value) -> u32 {
    payload
        .get("uid")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or_else(current_uid)
}

pub fn expanduser(raw: &str, home_override: Option<&str>) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") {
        let home = home_override
            .map(ToOwned::to_owned)
            .or_else(|| std::env::var("HOME").ok())
            .unwrap_or_default();
        if !home.is_empty() {
            if raw == "~" {
                return PathBuf::from(home);
            }
            return PathBuf::from(home).join(&raw[2..]);
        }
    }
    PathBuf::from(raw)
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Mirrors Python's `Path(path).expanduser().resolve(strict=False)` / `os.path.realpath`.
pub fn resolve_non_strict(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    // Walk up until we find an existing ancestor we can canonicalize, then join tail.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = abs.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cursor) {
            let mut result = canon;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return lexical_normalize(&result);
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) if parent != cursor => {
                tail.push(name.to_os_string());
                cursor = parent;
            }
            _ => return lexical_normalize(&abs),
        }
    }
}

pub fn is_within(path: &str, root: &str) -> bool {
    let trimmed = root.trim_end_matches('/');
    let norm_root = if trimmed.is_empty() { "/" } else { trimmed };
    if norm_root == "/" {
        return path.starts_with('/');
    }
    path == norm_root
        || (path.starts_with(norm_root) && path.as_bytes().get(norm_root.len()) == Some(&b'/'))
}

pub fn relpath(path: &Path, start: &Path) -> String {
    let a = lexical_normalize(path);
    let b = lexical_normalize(start);
    let ac: Vec<_> = a.components().collect();
    let bc: Vec<_> = b.components().collect();
    let mut common = 0usize;
    while common < ac.len() && common < bc.len() && ac[common] == bc[common] {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..bc.len() {
        parts.push("..".to_owned());
    }
    for comp in &ac[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

pub fn nearest_existing(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        match cur.parent() {
            Some(p) if p != cur => cur = p.to_path_buf(),
            _ => break,
        }
    }
    cur
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn to_sorted_json_string(v: &Value, pretty_indent: Option<usize>) -> OpsResult<String> {
    let sorted = sort_json_value(v);
    match pretty_indent {
        None => serde_json::to_string(&sorted)
            .map_err(|e| OpsError::value_error(format!("json encode failed: {e}"))),
        Some(indent) => {
            let mut buf = Vec::new();
            let indent_bytes = " ".repeat(indent);
            let formatter = serde_json::ser::PrettyFormatter::with_indent(indent_bytes.as_bytes());
            let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
            serde::Serialize::serialize(&sorted, &mut ser)
                .map_err(|e| OpsError::value_error(format!("json encode failed: {e}")))?;
            String::from_utf8(buf)
                .map_err(|e| OpsError::value_error(format!("utf8 encode failed: {e}")))
        }
    }
}

pub fn map_io_err(err: &io::Error) -> OpsError {
    match err.kind() {
        io::ErrorKind::NotFound => OpsError::file_not_found(err.to_string()),
        io::ErrorKind::AlreadyExists => OpsError::file_exists(err.to_string()),
        io::ErrorKind::PermissionDenied => OpsError::permission_error(err.to_string()),
        _ => OpsError::os_error(err.to_string()),
    }
}

#[cfg(unix)]
pub fn is_private_dir(path: &Path, expected_uid: u32) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.file_type().is_dir()
        && meta.uid() == expected_uid
        && (meta.mode() & 0o077) == 0
}

#[cfg(not(unix))]
pub fn is_private_dir(path: &Path, _expected_uid: u32) -> bool {
    path.is_dir()
}

#[cfg(unix)]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.mode() & 0o111) != 0
}

#[cfg(not(unix))]
pub fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

pub fn local_datetime_from_ts(ts: f64) -> DateTime<Local> {
    if !ts.is_finite() {
        return DateTime::<Utc>::UNIX_EPOCH.with_timezone(&Local);
    }
    let secs = ts.floor() as i64;
    let nanos = ((ts - secs as f64).clamp(0.0, 0.999_999_999) * 1e9) as u32;
    DateTime::<Utc>::from_timestamp(secs, nanos)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .with_timezone(&Local)
}

pub fn format_local_hhmm(ts: f64) -> String {
    local_datetime_from_ts(ts).format("%H:%M").to_string()
}

pub fn format_local_iso(ts: f64) -> String {
    local_datetime_from_ts(ts)
        .format("%Y-%m-%dT%H:%M:%S%z")
        .to_string()
}

pub fn format_local_ymd(ts: f64) -> String {
    local_datetime_from_ts(ts).format("%Y-%m-%d").to_string()
}

pub fn format_local_ymdhms(ts: f64) -> String {
    local_datetime_from_ts(ts)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub fn parse_local_ymdhms(raw: &str) -> Option<f64> {
    let naive = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").ok()?;
    let dt = Local.from_local_datetime(&naive).earliest()?;
    Some(dt.timestamp() as f64)
}

pub fn utc_now_iso_micros() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

pub fn utc_now_iso_secs() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub fn fnmatch_case(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_inner(&t, &p)
}

fn fnmatch_inner(t: &[char], p: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '?' {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == '[' {
            if let Some((matched, next_pi)) = match_bracket(t[ti], &p[pi + 1..]) {
                if matched {
                    ti += 1;
                    pi += 1 + next_pi;
                    continue;
                }
            } else if p[pi] == t[ti] {
                ti += 1;
                pi += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                star_ti += 1;
                ti = star_ti;
                pi = sp + 1;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == t[ti] {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_bracket(ch: char, rest: &[char]) -> Option<(bool, usize)> {
    let mut i = 0;
    let negate = if i < rest.len() && matches!(rest[i], '!' | '^') {
        i += 1;
        true
    } else {
        false
    };
    let mut matched = false;
    let start = i;
    while i < rest.len() {
        if rest[i] == ']' && i > start {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        if i + 2 < rest.len() && rest[i + 1] == '-' && rest[i + 2] != ']' {
            if ch >= rest[i] && ch <= rest[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == rest[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-serverctl-common-{label}-{}-{}",
                std::process::id(),
                TMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).expect("create test temp dir");
            Self(dir)
        }
    }

    impl Drop for ScopedDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn field_extractors_coerce_types_and_report_typed_missing_errors() {
        let payload = json!({
            "name": "worker",
            "flag": true,
            "int_i": 42,
            "int_f": 7.9,
            "int_s": "-12",
            "int_bad": "abc",
            "flt_f": 3.5,
            "flt_i": 9,
            "flt_s": "2.25",
            "vec": ["a", 1, "b", null],
            "map": {"k1": "v1", "k2": 99, "k3": true, "k4": null},
            "uid": 1234,
        });

        assert_eq!(str_field(&payload, "name").unwrap(), "worker");
        let missing = str_field(&payload, "absent").expect_err("missing string");
        assert_eq!(missing.error_type, "ValueError");
        assert_eq!(missing.message, "missing string field: absent");
        let wrong_type = str_field(&payload, "int_i").expect_err("non-string");
        assert_eq!(wrong_type.error_type, "ValueError");
        assert_eq!(wrong_type.message, "missing string field: int_i");

        assert_eq!(opt_str_field(&payload, "name"), Some("worker"));
        assert_eq!(opt_str_field(&payload, "absent"), None);

        assert!(bool_field(&payload, "flag", false));
        assert!(!bool_field(&payload, "absent", false));
        assert!(bool_field(&payload, "int_i", true));

        assert_eq!(i64_field(&payload, "int_i", 0), 42);
        assert_eq!(i64_field(&payload, "int_f", 0), 7);
        assert_eq!(i64_field(&payload, "int_s", 0), -12);
        assert_eq!(i64_field(&payload, "int_bad", 99), 99);
        assert_eq!(i64_field(&payload, "absent", -1), -1);

        assert_eq!(f64_field(&payload, "flt_f", 0.0), 3.5);
        assert_eq!(f64_field(&payload, "flt_i", 0.0), 9.0);
        assert_eq!(f64_field(&payload, "flt_s", 0.0), 2.25);
        assert_eq!(f64_field(&payload, "int_bad", 1.5), 1.5);
        assert_eq!(
            f64_field(&json!({"nan": "NaN", "inf": "inf"}), "nan", 1.5),
            1.5
        );
        assert_eq!(
            f64_field(&json!({"nan": "NaN", "inf": "inf"}), "inf", 1.5),
            1.5
        );
        assert_eq!(
            local_datetime_from_ts(f64::NAN),
            DateTime::<Utc>::UNIX_EPOCH.with_timezone(&Local)
        );
        assert_eq!(
            local_datetime_from_ts(f64::INFINITY),
            DateTime::<Utc>::UNIX_EPOCH.with_timezone(&Local)
        );

        assert_eq!(str_vec_field(&payload, "vec"), vec!["a", "b"]);
        assert!(str_vec_field(&payload, "absent").is_empty());

        let map = str_map_field(&payload, "map");
        assert_eq!(map.get("k1").map(String::as_str), Some("v1"));
        assert_eq!(map.get("k2").map(String::as_str), Some("99"));
        assert_eq!(map.get("k3").map(String::as_str), Some("true"));
        assert!(!map.contains_key("k4"));

        assert_eq!(payload_uid(&payload), 1234);
        assert_eq!(payload_uid(&json!({})), current_uid());
    }

    #[test]
    fn path_normalization_confinement_relpath_and_nearest_existing() {
        assert_eq!(
            expanduser("~", Some("/home/alice")),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            expanduser("~/work/a", Some("/home/alice")),
            PathBuf::from("/home/alice/work/a")
        );
        assert_eq!(
            expanduser("/etc/hosts", Some("/home/alice")),
            PathBuf::from("/etc/hosts")
        );

        assert_eq!(
            lexical_normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(
            lexical_normalize(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
        assert_eq!(lexical_normalize(Path::new(".")), PathBuf::from("."));

        // Component boundary check: /opt/app-other is NOT within /opt/app.
        assert!(is_within("/opt/app", "/opt/app"));
        assert!(is_within("/opt/app/bin", "/opt/app/"));
        assert!(!is_within("/opt/app-other/bin", "/opt/app"));
        assert!(is_within("/anywhere", "/"));
        assert!(!is_within("relative", "/"));

        assert_eq!(relpath(Path::new("/a/b/c"), Path::new("/a/b")), "c");
        assert_eq!(relpath(Path::new("/a/b"), Path::new("/a/b")), ".");
        assert_eq!(relpath(Path::new("/a/x"), Path::new("/a/b/c")), "../../x");

        let dir = ScopedDir::new("paths");
        let missing_deep = dir.0.join("does-not-exist").join("leaf");
        assert_eq!(nearest_existing(&missing_deep), dir.0);
        let resolved = resolve_non_strict(&missing_deep);
        assert!(resolved.ends_with("does-not-exist/leaf"));
    }

    #[test]
    fn hashing_sorted_json_io_errors_and_private_dir_checks() {
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let raw = json!({"z": 1, "a": [{"d": 2, "b": 3}]});
        let compact = to_sorted_json_string(&raw, None).unwrap();
        assert_eq!(compact, r#"{"a":[{"b":3,"d":2}],"z":1}"#);
        let pretty = to_sorted_json_string(&raw, Some(2)).unwrap();
        assert!(pretty.contains("\n  \"a\": ["));
        assert!(pretty.find("\"a\"").unwrap() < pretty.find("\"z\"").unwrap());

        assert_eq!(
            map_io_err(&io::Error::new(io::ErrorKind::NotFound, "x")).error_type,
            "FileNotFoundError"
        );
        assert_eq!(
            map_io_err(&io::Error::new(io::ErrorKind::AlreadyExists, "x")).error_type,
            "FileExistsError"
        );
        assert_eq!(
            map_io_err(&io::Error::new(io::ErrorKind::PermissionDenied, "x")).error_type,
            "PermissionError"
        );
        assert_eq!(map_io_err(&io::Error::other("x")).error_type, "OSError");

        let dir = ScopedDir::new("fs");
        let sub = dir.0.join("sub");
        fs::create_dir_all(&sub).expect("create sub dir");
        let target = sub.join("data.bin");
        fs::write(&target, b"abc").expect("write sample file");
        assert_eq!(
            sha256_file(&target).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(!is_executable_file(&target));

        #[cfg(unix)]
        {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(is_executable_file(&target));

            let uid = current_uid();
            let priv_dir = dir.0.join("priv");
            fs::create_dir(&priv_dir).unwrap();
            fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(is_private_dir(&priv_dir, uid));
            assert!(!is_private_dir(&priv_dir, uid.wrapping_add(1)));

            let loose_dir = dir.0.join("loose");
            fs::create_dir(&loose_dir).unwrap();
            fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o750)).unwrap();
            assert!(!is_private_dir(&loose_dir, uid));
        }
    }

    #[test]
    fn fnmatch_and_time_formatters_match_glob_and_roundtrip_semantics() {
        assert!(fnmatch_case("hello.rs", "*.rs"));
        assert!(fnmatch_case("a1b", "a[0-9]b"));
        assert!(!fnmatch_case("axb", "a[0-9]b"));
        assert!(fnmatch_case("axb", "a[!0-9]b"));
        assert!(fnmatch_case("axb", "a[^0-9]b"));
        assert!(fnmatch_case("abc", "a?c"));
        assert!(!fnmatch_case("abbc", "a?c"));
        assert!(fnmatch_case("a[b", "a[b"));
        assert!(fnmatch_case("foo-bar-baz", "foo*baz"));
        assert!(fnmatch_case("foo", "foo***"));

        let ts = 1_700_000_000.0;
        let ymdhms = format_local_ymdhms(ts);
        let parsed = parse_local_ymdhms(&ymdhms).expect("roundtrip local ymdhms");
        assert_eq!(parsed, ts);
        assert_eq!(parse_local_ymdhms("not-a-date"), None);
        assert_eq!(format_local_hhmm(ts).len(), 5);
        assert_eq!(format_local_ymd(ts).len(), 10);
        assert!(format_local_iso(ts).contains('T'));
        assert!(unix_now_secs() > 1_700_000_000.0);
        assert!(unix_now_ns() > 0);
        assert!(utc_now_iso_micros().contains('T'));
        assert!(utc_now_iso_secs().contains('T'));
    }
}
