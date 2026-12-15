//! Pure-Rust binary `.tfix` persistence, prefix queries, freshness/refresh
//! calculations, and disk retention scanning for `tree_index` and
//! `tree_index_storage`.

use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use crate::error::{ProjectError, ProjectResult};
use crate::glob_match;

pub const DISK_MAGIC: &[u8; 8] = b"TFIX003\n";
const HEADER_SIZE: usize = 8 + 8 + 4 + 2; // <8sdIH = 22 bytes

fn encode_tfix_bytes(
    root: &str,
    built_at: f64,
    paths: &[String],
    sizes: &[i64],
    mtimes: &[i64],
    partial_dirs: &[String],
) -> ProjectResult<Vec<u8>> {
    if paths.len() != sizes.len() || paths.len() != mtimes.len() {
        return Err(ProjectError::value("column length mismatch"));
    }
    let root_b = root.as_bytes();
    if root_b.len() > u16::MAX as usize {
        return Err(ProjectError::value("root path exceeds u16 length"));
    }
    let count =
        u32::try_from(paths.len()).map_err(|_| ProjectError::value("path count exceeds u32"))?;
    let paths_joined = paths.join("\n");
    let paths_b = paths_joined.as_bytes();
    let paths_len =
        u32::try_from(paths_b.len()).map_err(|_| ProjectError::value("paths blob exceeds u32"))?;
    let mut sorted_partials: Vec<&str> = partial_dirs.iter().map(String::as_str).collect();
    sorted_partials.sort_unstable();
    let partial_joined = sorted_partials.join("\n");
    let partial_b = partial_joined.as_bytes();
    let partial_len = u32::try_from(partial_b.len())
        .map_err(|_| ProjectError::value("partial_dirs blob exceeds u32"))?;

    let total_len =
        HEADER_SIZE + root_b.len() + paths.len() * 16 + 4 + paths_b.len() + 4 + partial_b.len();
    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(DISK_MAGIC);
    buf.extend_from_slice(&built_at.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&(root_b.len() as u16).to_le_bytes());
    buf.extend_from_slice(root_b);
    for &s in sizes {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    for &m in mtimes {
        buf.extend_from_slice(&m.to_le_bytes());
    }
    buf.extend_from_slice(&paths_len.to_le_bytes());
    buf.extend_from_slice(paths_b);
    buf.extend_from_slice(&partial_len.to_le_bytes());
    buf.extend_from_slice(partial_b);
    Ok(buf)
}

/// Compute exact TFIX003 byte length without allocating the full payload.
pub fn tfix_blob_size(root: &str, paths: &[String], partial_dirs: &[String]) -> usize {
    let paths_len: usize = if paths.is_empty() {
        0
    } else {
        paths.iter().map(String::len).sum::<usize>() + paths.len() - 1
    };
    let partial_len: usize = if partial_dirs.is_empty() {
        0
    } else {
        partial_dirs.iter().map(String::len).sum::<usize>() + partial_dirs.len() - 1
    };
    HEADER_SIZE + root.len() + paths.len() * 16 + 4 + paths_len + 4 + partial_len
}

/// Encode a TFIX003 blob into raw bytes for atomic persistence.
pub fn encode_blob(
    root: &str,
    built_at: f64,
    paths: &[String],
    sizes: &[i64],
    mtimes: &[i64],
    partial_dirs: &[String],
) -> ProjectResult<Vec<u8>> {
    encode_tfix_bytes(root, built_at, paths, sizes, mtimes, partial_dirs)
}

/// Write a TFIX003 blob directly to `tmp_path` and return its byte length.
pub fn persist_write(
    root: &str,
    built_at: f64,
    paths: &[String],
    sizes: &[i64],
    mtimes: &[i64],
    partial_dirs: &[String],
    tmp_path: &str,
) -> ProjectResult<usize> {
    let blob = encode_tfix_bytes(root, built_at, paths, sizes, mtimes, partial_dirs)?;
    let mut f = File::create(tmp_path)
        .map_err(|e| ProjectError::os(format!("cannot create {tmp_path}: {e}")))?;
    f.write_all(&blob)
        .map_err(|e| ProjectError::os(format!("cannot write {tmp_path}: {e}")))?;
    Ok(blob.len())
}

/// Read and validate a TFIX003 snapshot on disk. Returns `None` on missing,
/// corrupt, magic-mismatched, or root-mismatched blobs.
pub fn load_disk(path: &str, expected_root: &str) -> Option<Value> {
    let blob = fs::read(path).ok()?;
    if blob.len() < HEADER_SIZE {
        return None;
    }
    if &blob[0..8] != DISK_MAGIC {
        return None;
    }
    let built_at = f64::from_le_bytes(blob[8..16].try_into().ok()?);
    let count = u32::from_le_bytes(blob[16..20].try_into().ok()?) as usize;
    let root_len = u16::from_le_bytes(blob[20..22].try_into().ok()?) as usize;
    let mut off = HEADER_SIZE;
    if blob.len() < off + root_len {
        return None;
    }
    let disk_root = std::str::from_utf8(&blob[off..off + root_len]).ok()?;
    if disk_root != expected_root {
        return None;
    }
    off += root_len;
    let nbytes = count.checked_mul(8)?;
    let two_nbytes = nbytes.checked_mul(2)?;
    if blob.len() < off.checked_add(two_nbytes)?.checked_add(4)? {
        return None;
    }
    let mut sizes = Vec::with_capacity(count);
    for i in 0..count {
        let start = off + i * 8;
        sizes.push(i64::from_le_bytes(blob[start..start + 8].try_into().ok()?));
    }
    off += nbytes;
    let mut mtimes = Vec::with_capacity(count);
    for i in 0..count {
        let start = off + i * 8;
        mtimes.push(i64::from_le_bytes(blob[start..start + 8].try_into().ok()?));
    }
    off += nbytes;
    let paths_len = u32::from_le_bytes(blob[off..off + 4].try_into().ok()?) as usize;
    off += 4;
    if off.checked_add(paths_len)?.checked_add(4)? > blob.len() {
        return None;
    }
    let paths: Vec<String> = if count > 0 {
        let s = std::str::from_utf8(&blob[off..off + paths_len]).ok()?;
        s.split('\n').map(str::to_owned).collect()
    } else {
        Vec::new()
    };
    off += paths_len;
    let partial_len = u32::from_le_bytes(blob[off..off + 4].try_into().ok()?) as usize;
    off += 4;
    if off.checked_add(partial_len)? != blob.len() {
        return None;
    }
    let partial_dirs: Vec<String> = if partial_len > 0 {
        let s = std::str::from_utf8(&blob[off..]).ok()?;
        s.split('\n').map(str::to_owned).collect()
    } else {
        Vec::new()
    };
    if paths.len() != count {
        return None;
    }
    if count > 0 && (paths.is_empty() || (paths[0].is_empty() && count > 1)) {
        return None;
    }
    Some(json!({
        "built_at": built_at,
        "paths": paths,
        "sizes": sizes,
        "mtimes": mtimes,
        "partial_dirs": partial_dirs,
    }))
}

pub fn prefix_bounds(paths: &[String], rel_prefix: &str) -> (usize, usize) {
    if rel_prefix.is_empty() || rel_prefix == "." {
        return (0, paths.len());
    }
    let trimmed = rel_prefix.trim_end_matches('/');
    let prefix = format!("{trimmed}/");
    let upper = format!("{trimmed}0"); // '0' == '/' + 1
    let lo = paths.partition_point(|p| p.as_str() < prefix.as_str());
    let hi = paths.partition_point(|p| p.as_str() < upper.as_str());
    (lo, hi)
}

pub fn covers(paths: &[String], partial_dirs: &[String], rel_prefix: &str) -> bool {
    let (lo, hi) = prefix_bounds(paths, rel_prefix);
    if hi <= lo {
        return false;
    }
    if !partial_dirs.is_empty() && !rel_prefix.is_empty() && rel_prefix != "." {
        let parts: Vec<&str> = rel_prefix.trim_matches('/').split('/').collect();
        for depth in 1..=parts.len() {
            let candidate = parts[..depth].join("/");
            if partial_dirs.iter().any(|p| p == &candidate) {
                return false;
            }
        }
    }
    true
}

pub fn find_matching(
    paths: &[String],
    sizes: &[i64],
    rel_prefix: &str,
    pattern: &str,
    cap: usize,
    case_sensitive: bool,
) -> ProjectResult<Vec<(String, i64)>> {
    let (lo, hi) = prefix_bounds(paths, rel_prefix);
    let matcher = glob_match::ProjectGlob::compile(pattern, case_sensitive)?;
    let mut out = Vec::new();
    for (i, p) in paths.iter().enumerate().take(hi).skip(lo) {
        if matcher.matches(p) {
            out.push((p.clone(), sizes.get(i).copied().unwrap_or(0)));
            if out.len() >= cap {
                break;
            }
        }
    }
    Ok(out)
}

pub fn grep_candidates(
    root: &str,
    paths: &[String],
    sizes: &[i64],
    rel_prefix: &str,
    include: Option<&str>,
) -> ProjectResult<(Vec<String>, i64)> {
    let (lo, hi) = prefix_bounds(paths, rel_prefix);
    let matcher = match include {
        Some(pat) if !pat.is_empty() => Some(glob_match::ProjectGlob::compile(pat, false)?),
        _ => None,
    };
    let mut out = Vec::new();
    let mut total: i64 = 0;
    for (i, p) in paths.iter().enumerate().take(hi).skip(lo) {
        if let Some(ref m) = matcher {
            if !m.matches(p) {
                continue;
            }
        }
        out.push(format!("{root}/{p}"));
        total += sizes.get(i).copied().unwrap_or(0);
    }
    Ok((out, total))
}

pub fn freshness_evidence(age_s: f64, base_s: f64, scheduled_refresh_s: f64) -> Option<Value> {
    let age = age_s.max(0.0);
    if age <= base_s {
        return None;
    }
    Some(json!({
        "ageSeconds": age,
        "baseRefreshSeconds": base_s,
        "scheduledRefreshSeconds": scheduled_refresh_s,
    }))
}

pub fn refresh_schedule(
    unchanged: bool,
    prev_unchanged_refreshes: i64,
    prev_refresh_after_s: f64,
    stale_after_s: f64,
    stable_refresh_max_s: f64,
) -> Value {
    if unchanged {
        let count = prev_unchanged_refreshes + 1;
        let next = stable_refresh_max_s.min(stale_after_s.max(prev_refresh_after_s * 2.0));
        json!({"unchanged_refreshes": count, "refresh_after_s": next})
    } else {
        json!({"unchanged_refreshes": 0, "refresh_after_s": stale_after_s})
    }
}

fn is_20_hex(s: &str) -> bool {
    s.len() == 20 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_staging_pid(name: &str) -> Option<i64> {
    let rest = name.strip_suffix("")?;
    if rest.len() < 20 + 10 {
        return None;
    }
    let (hex_part, tail) = rest.split_at(20);
    if !is_20_hex(hex_part) {
        return None;
    }
    let after = tail.strip_prefix(".tfix.tmp.")?;
    let mut parts = after.split('.');
    let pid_s = parts.next()?;
    let tid_s = parts.next()?;
    let ns_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if pid_s.is_empty()
        || pid_s.starts_with('0')
        || !pid_s.bytes().all(|b| b.is_ascii_digit())
        || tid_s.is_empty()
        || !tid_s.bytes().all(|b| b.is_ascii_digit())
        || ns_s.is_empty()
        || !ns_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    pid_s.parse::<i64>().ok()
}

fn is_blob_name(name: &str) -> bool {
    name.len() == 25 && name.ends_with(".tfix") && is_20_hex(&name[..20])
}

/// Scan `parent_dir` for `tree_index_storage.prepare_write`.
/// Returns `{ok, entries: [[mtime, name, size]], total, replacement, stale_staging: [[name, pid]]}`.
pub fn storage_scan_dir(
    parent_dir: &str,
    target_name: &str,
    owner_uid: Option<u32>,
    now_s: f64,
    orphan_age_s: f64,
) -> Value {
    let rd = match fs::read_dir(parent_dir) {
        Ok(it) => it,
        Err(_) => return json!({"ok": false}),
    };
    let mut entries: Vec<(f64, String, u64)> = Vec::new();
    let mut stale_staging: Vec<(String, i64)> = Vec::new();
    let mut total: u64 = 0;
    let mut replacement: u64 = 0;

    for item in rd {
        let entry = match item {
            Ok(e) => e,
            Err(_) => return json!({"ok": false}),
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let complete = is_blob_name(&name);
        let staging_pid = if !complete {
            parse_staging_pid(&name)
        } else {
            None
        };
        if !complete && staging_pid.is_none() {
            continue;
        }
        let info = match fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => return json!({"ok": false}),
        };
        let is_reg = (crate::fs_compat::meta_mode(&info) & 0o170000) == 0o100000;
        #[cfg(unix)]
        let owned_single_link = {
            use std::os::unix::fs::MetadataExt;
            info.nlink() == 1 && !owner_uid.is_some_and(|u| info.uid() != u)
        };
        #[cfg(not(unix))]
        let owned_single_link = {
            let _ = owner_uid;
            true
        };
        if !is_reg || !owned_single_link {
            continue;
        }
        let mtime = crate::fs_compat::meta_mtime_secs_f64(&info);
        if let Some(pid) = staging_pid {
            if now_s - mtime > orphan_age_s {
                stale_staging.push((name, pid));
            }
            continue;
        }
        let size = info.len();
        total += size;
        if name == target_name {
            replacement = size;
        }
        entries.push((mtime, name, size));
    }
    entries.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let _ = Path::new(parent_dir);
    json!({
        "ok": true,
        "entries": entries.into_iter().map(|(m, n, s)| json!([m, n, s])).collect::<Vec<_>>(),
        "total": total,
        "replacement": replacement,
        "stale_staging": stale_staging.into_iter().map(|(n, p)| json!([n, p])).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;

    #[test]
    fn tfix_blob_encode_persist_load_and_corruption_rejection() {
        let dir = TempDirGuard::new("tree-index-").unwrap();
        let paths = vec![
            "docs/readme.md".to_owned(),
            "src/a.rs".to_owned(),
            "src/sub/b.rs".to_owned(),
        ];
        let sizes = vec![100, 250, 500];
        let mtimes = vec![10, 20, 30];
        let partials = vec!["vendor".to_owned()];

        let expected_len = tfix_blob_size("/repo", &paths, &partials);
        let blob = encode_blob("/repo", 1234.5, &paths, &sizes, &mtimes, &partials).unwrap();
        assert_eq!(blob.len(), expected_len);

        let file = dir.path().join("0123456789abcdef0123.tfix");
        let written = persist_write(
            "/repo",
            1234.5,
            &paths,
            &sizes,
            &mtimes,
            &partials,
            file.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(written, expected_len);

        // Exact root loads cleanly
        let loaded = load_disk(file.to_str().unwrap(), "/repo").expect("valid tfix loads");
        assert_eq!(loaded["built_at"], 1234.5);
        assert_eq!(loaded["paths"], json!(paths));
        assert_eq!(loaded["sizes"], json!(sizes));
        assert_eq!(loaded["partial_dirs"], json!(partials));

        // Mismatched root, bad magic, or truncated blob all return None
        assert_eq!(load_disk(file.to_str().unwrap(), "/other"), None);
        let corrupt = dir.path().join("corrupt.tfix");
        fs::write(&corrupt, b"BADMAGIC12345678901234567890").unwrap();
        assert_eq!(load_disk(corrupt.to_str().unwrap(), "/repo"), None);
        fs::write(&corrupt, &blob[..blob.len() - 3]).unwrap();
        assert_eq!(load_disk(corrupt.to_str().unwrap(), "/repo"), None);

        // Column length mismatch returns ProjectError::Value
        let err = encode_blob("/repo", 0.0, &paths, &[1], &mtimes, &[]).unwrap_err();
        assert_eq!(err, ProjectError::Value("column length mismatch".into()));
    }

    #[test]
    fn prefix_bounds_covers_matching_grep_candidates_freshness_and_storage_scan() {
        let paths = vec![
            "docs/a.md".to_owned(),
            "src/a.rs".to_owned(),
            "src/sub/b.rs".to_owned(),
            "src2/c.rs".to_owned(),
        ];
        let sizes = vec![10, 20, 30, 40];
        let partials = vec!["src/sub".to_owned()];

        assert_eq!(prefix_bounds(&paths, ""), (0, 4));
        assert_eq!(prefix_bounds(&paths, "src"), (1, 3));
        assert_eq!(prefix_bounds(&paths, "missing"), (1, 1));

        assert!(covers(&paths, &partials, "src"));
        assert!(!covers(&paths, &partials, "src/sub"));
        assert!(!covers(&paths, &partials, "missing"));

        let matches = find_matching(&paths, &sizes, "src", "*.rs", 1, true).unwrap();
        assert_eq!(matches, vec![("src/a.rs".to_owned(), 20)]);

        let (cands, total) = grep_candidates("/repo", &paths, &sizes, "src", Some("*.rs")).unwrap();
        assert_eq!(cands, vec!["/repo/src/a.rs", "/repo/src/sub/b.rs"]);
        assert_eq!(total, 50);

        assert_eq!(freshness_evidence(5.0, 10.0, 20.0), None);
        let stale = freshness_evidence(15.0, 10.0, 20.0).unwrap();
        assert_eq!(stale["ageSeconds"], 15.0);

        let backed_off = refresh_schedule(true, 1, 30.0, 10.0, 100.0);
        assert_eq!(backed_off["unchanged_refreshes"], 2);
        assert_eq!(backed_off["refresh_after_s"], 60.0);
        let reset = refresh_schedule(false, 4, 100.0, 10.0, 100.0);
        assert_eq!(reset["unchanged_refreshes"], 0);
        assert_eq!(reset["refresh_after_s"], 10.0);

        // storage_scan_dir distinguishes valid .tfix blobs and stale staging files
        let dir = TempDirGuard::new("tree-scan-").unwrap();
        let valid_name = "0123456789abcdef0123.tfix";
        let stale_name = "0123456789abcdef0123.tfix.tmp.4242.1.99";
        fs::write(dir.path().join(valid_name), b"12345").unwrap();
        fs::write(dir.path().join(stale_name), b"tmp").unwrap();
        fs::write(dir.path().join("ignore.txt"), b"x").unwrap();

        let scan = storage_scan_dir(
            dir.path().to_str().unwrap(),
            valid_name,
            None,
            f64::MAX / 2.0,
            60.0,
        );
        assert_eq!(scan["ok"], true);
        assert_eq!(scan["total"], 5);
        assert_eq!(scan["replacement"], 5);
        assert_eq!(scan["stale_staging"], json!([[stale_name, 4242]]));
        assert_eq!(
            storage_scan_dir("/nonexistent/tree/dir", valid_name, None, 0.0, 1.0)["ok"],
            false
        );
    }
}
