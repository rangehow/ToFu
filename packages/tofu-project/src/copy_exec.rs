//! Pure-Rust filesystem execution engine for `lib/project_mod/copy_engine.py`.
//!
//! Zero `unsafe`, zero new crates. Implements GNU-compatible quoting, tree walk
//! and validation, sparse-preserving file copy, metadata preservation, symlinks,
//! hardlinks, and directory creation.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const COPY_BUFFER: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub struct QuoteStyle {
    pub lq: &'static str,
    pub rq: &'static str,
}

impl QuoteStyle {
    pub fn from_utf8(utf8: bool) -> Self {
        if utf8 {
            Self {
                lq: "\u{2018}",
                rq: "\u{2019}",
            }
        } else {
            Self { lq: "'", rq: "'" }
        }
    }

    pub fn q(&self, path: &str) -> String {
        format!("{}{}{}", self.lq, path, self.rq)
    }
}

fn os_strerror(err: &io::Error) -> String {
    let raw = err.to_string();
    if let Some(idx) = raw.rfind(" (os error ") {
        if raw.ends_with(')') {
            return raw[..idx].to_owned();
        }
    }
    raw
}

fn resolve_path(cwd: &str, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(cwd).join(p)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

/// Best-effort equivalent of Python `os.path.realpath`: resolves the longest
/// existing ancestor via `fs::canonicalize` and appends the remaining suffix.
fn realpath_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let lex = normalize_lexical(path);
    let mut cur = lex.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut result = canon;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return lex,
        }
    }
}

fn ns_to_system_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        let abs = ns.unsigned_abs();
        UNIX_EPOCH
            .checked_sub(Duration::from_nanos(abs))
            .unwrap_or(UNIX_EPOCH)
    }
}

fn stat_atime_ns(meta: &fs::Metadata) -> i64 {
    meta.atime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.atime_nsec())
}

fn stat_mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

fn is_dir_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o040000
}

fn is_reg_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o100000
}

fn is_lnk_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o120000
}

fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn apply_file_times(dst: &File, atime_ns: i64, mtime_ns: i64) {
    let times = FileTimes::new()
        .set_accessed(ns_to_system_time(atime_ns))
        .set_modified(ns_to_system_time(mtime_ns));
    let _ = dst.set_times(times);
}

fn apply_path_metadata(dst_path: &Path, mode: u32, atime_ns: i64, mtime_ns: i64, follow: bool) {
    if follow {
        let _ = fs::set_permissions(dst_path, fs::Permissions::from_mode(mode & 0o7777));
        if let Ok(f) = OpenOptions::new().write(true).open(dst_path) {
            apply_file_times(&f, atime_ns, mtime_ns);
        } else if let Ok(f) = File::open(dst_path) {
            apply_file_times(&f, atime_ns, mtime_ns);
        }
    }
}

#[derive(Clone, Debug)]
pub struct SourceSpec {
    pub display: String,
    pub follow_root: bool,
}

#[derive(Clone, Debug)]
pub struct WalkPlanInput {
    pub sources: Vec<SourceSpec>,
    pub dest: String,
    pub cwd: String,
    pub recursive: bool,
    pub one_file_system: bool,
    pub utf8_locale: bool,
}

/// Walk all sources in a copy plan and bucket them into dirs, files, symlinks,
/// and errors with GNU-compatible diagnostics.
pub fn walk_sources(input: &WalkPlanInput) -> Value {
    let q = QuoteStyle::from_utf8(input.utf8_locale);
    let dest_display = input.dest.as_str();
    let dest_abs = resolve_path(&input.cwd, dest_display);
    let dest_kind = match fs::metadata(&dest_abs) {
        Ok(st) => {
            if is_dir_mode(st.mode()) {
                Some("dir")
            } else {
                Some("other")
            }
        }
        Err(_) => None,
    };

    let mut errors: Vec<String> = Vec::new();
    let mut dirs: Vec<Value> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    let mut symlinks: Vec<Value> = Vec::new();

    if input.sources.len() > 1 && dest_kind != Some("dir") {
        errors.push(format!(
            "cp: target {} is not a directory",
            q.q(dest_display)
        ));
        return json!({
            "dirs": dirs,
            "files": files,
            "symlinks": symlinks,
            "errors": errors,
        });
    }

    for source in &input.sources {
        let src_abs = resolve_path(&input.cwd, &source.display);
        let st = if source.follow_root {
            fs::metadata(&src_abs)
        } else {
            fs::symlink_metadata(&src_abs)
        };
        let st = match st {
            Ok(s) => s,
            Err(err) => {
                errors.push(format!(
                    "cp: cannot stat {}: {}",
                    q.q(&source.display),
                    os_strerror(&err)
                ));
                continue;
            }
        };
        if source.follow_root && !is_dir_mode(st.mode()) {
            errors.push(format!(
                "cp: cannot stat {}: Not a directory",
                q.q(&source.display)
            ));
            continue;
        }
        let is_symlink = is_lnk_mode(st.mode()) && !source.follow_root;
        let trimmed = source.display.trim_end_matches('/');
        let base_name = trimmed.rsplit('/').next().unwrap_or(trimmed);
        let base_name = if base_name.is_empty() {
            trimmed
        } else {
            base_name
        };

        let (dst_abs, dst_disp) = if dest_kind == Some("dir") {
            let da = dest_abs.join(base_name);
            let dd = format!("{}/{}", dest_display.trim_end_matches('/'), base_name);
            (da, dd)
        } else {
            (dest_abs.clone(), dest_display.to_owned())
        };

        if is_dir_mode(st.mode()) {
            if !input.recursive {
                errors.push(format!("cp: omitting directory {}", q.q(&source.display)));
                continue;
            }
            let src_real = realpath_best_effort(&src_abs);
            let dst_real = realpath_best_effort(&dst_abs);
            let src_real_s = src_real.to_string_lossy();
            let dst_real_s = dst_real.to_string_lossy();
            if dst_real_s == src_real_s
                || dst_real_s.starts_with(&format!("{}/", src_real_s.trim_end_matches('/')))
            {
                errors.push(format!(
                    "cp: cannot copy a directory, {}, into itself, {}",
                    q.q(&source.display),
                    q.q(&dst_disp)
                ));
                continue;
            }
            if lexists(&dst_abs) && !dst_abs.is_dir() {
                errors.push(format!(
                    "cp: cannot overwrite non-directory {} with directory {}",
                    q.q(&dst_disp),
                    q.q(&source.display)
                ));
                continue;
            }
            walk_tree(
                &src_abs,
                &source.display,
                &dst_abs,
                &dst_disp,
                &st,
                st.dev(),
                input.one_file_system,
                &q,
                &mut dirs,
                &mut files,
                &mut symlinks,
                &mut errors,
            );
        } else if is_symlink {
            let lmeta = fs::symlink_metadata(&src_abs).unwrap_or(st);
            symlinks.push(meta_entry_json(
                &src_abs,
                &source.display,
                &dst_abs,
                &dst_disp,
                &lmeta,
            ));
        } else if is_reg_mode(st.mode()) {
            files.push(meta_entry_json(
                &src_abs,
                &source.display,
                &dst_abs,
                &dst_disp,
                &st,
            ));
        } else {
            errors.push(format!(
                "cp: cannot copy special file {}",
                q.q(&source.display)
            ));
        }
    }

    json!({
        "dirs": dirs,
        "files": files,
        "symlinks": symlinks,
        "errors": errors,
    })
}

fn dir_entry_json(
    depth: usize,
    src_abs: &Path,
    src_disp: &str,
    dst_abs: &Path,
    dst_disp: &str,
    st: &fs::Metadata,
) -> Value {
    json!({
        "depth": depth,
        "src_abs": src_abs.to_string_lossy(),
        "src_disp": src_disp,
        "dst_abs": dst_abs.to_string_lossy(),
        "dst_disp": dst_disp,
        "mode": st.mode(),
        "atime_ns": stat_atime_ns(st),
        "mtime_ns": stat_mtime_ns(st),
    })
}

fn meta_entry_json(
    src_abs: &Path,
    src_disp: &str,
    dst_abs: &Path,
    dst_disp: &str,
    st: &fs::Metadata,
) -> Value {
    json!({
        "src_abs": src_abs.to_string_lossy(),
        "src_disp": src_disp,
        "dst_abs": dst_abs.to_string_lossy(),
        "dst_disp": dst_disp,
        "mode": st.mode(),
        "size": st.size(),
        "blocks": st.blocks(),
        "dev": st.dev(),
        "ino": st.ino(),
        "nlink": st.nlink(),
        "atime_ns": stat_atime_ns(st),
        "mtime_ns": stat_mtime_ns(st),
    })
}

#[allow(clippy::too_many_arguments)]
fn walk_tree(
    src_abs: &Path,
    src_display: &str,
    dst_abs: &Path,
    dst_display: &str,
    src_stat: &fs::Metadata,
    root_dev: u64,
    one_file_system: bool,
    q: &QuoteStyle,
    dirs: &mut Vec<Value>,
    files: &mut Vec<Value>,
    symlinks: &mut Vec<Value>,
    errors: &mut Vec<String>,
) {
    dirs.push(dir_entry_json(
        0,
        src_abs,
        src_display,
        dst_abs,
        dst_display,
        src_stat,
    ));
    let mut stack: Vec<(PathBuf, String, PathBuf, String, usize)> = vec![(
        src_abs.to_path_buf(),
        src_display.to_owned(),
        dst_abs.to_path_buf(),
        dst_display.to_owned(),
        0,
    )];
    let mut seen_dirs: HashSet<(u64, u64)> = HashSet::new();
    seen_dirs.insert((src_stat.dev(), src_stat.ino()));

    while let Some((cur_abs, cur_disp, cur_dst_abs, cur_dst_disp, depth)) = stack.pop() {
        let rd = match fs::read_dir(&cur_abs) {
            Ok(it) => it,
            Err(err) => {
                errors.push(format!(
                    "cp: cannot access {}: {}",
                    q.q(&cur_disp),
                    os_strerror(&err)
                ));
                continue;
            }
        };
        for item in rd {
            let entry = match item {
                Ok(e) => e,
                Err(err) => {
                    errors.push(format!(
                        "cp: cannot access {}: {}",
                        q.q(&cur_disp),
                        os_strerror(&err)
                    ));
                    continue;
                }
            };
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            let e_path = entry.path();
            let e_disp = format!("{}/{}", cur_disp.trim_end_matches('/'), name_s);
            let e_dst_abs = cur_dst_abs.join(&name);
            let e_dst_disp = format!("{}/{}", cur_dst_disp.trim_end_matches('/'), name_s);
            let st = match fs::symlink_metadata(&e_path) {
                Ok(s) => s,
                Err(err) => {
                    errors.push(format!(
                        "cp: cannot stat {}: {}",
                        q.q(&e_disp),
                        os_strerror(&err)
                    ));
                    continue;
                }
            };
            if is_dir_mode(st.mode()) {
                if one_file_system && st.dev() != root_dev {
                    continue;
                }
                let rel_depth = depth + 1;
                dirs.push(dir_entry_json(
                    rel_depth,
                    &e_path,
                    &e_disp,
                    &e_dst_abs,
                    &e_dst_disp,
                    &st,
                ));
                stack.push((e_path, e_disp, e_dst_abs, e_dst_disp, rel_depth));
            } else if is_lnk_mode(st.mode()) {
                symlinks.push(meta_entry_json(
                    &e_path,
                    &e_disp,
                    &e_dst_abs,
                    &e_dst_disp,
                    &st,
                ));
            } else if is_reg_mode(st.mode()) {
                files.push(meta_entry_json(
                    &e_path,
                    &e_disp,
                    &e_dst_abs,
                    &e_dst_disp,
                    &st,
                ));
            } else {
                errors.push(format!("cp: cannot copy special file {}", q.q(&e_disp)));
            }
        }
    }
}

pub fn make_dir(
    src_disp: &str,
    dst_abs: &str,
    dst_disp: &str,
    verbose: bool,
    utf8_locale: bool,
) -> Value {
    let q = QuoteStyle::from_utf8(utf8_locale);
    if let Err(err) = fs::create_dir_all(dst_abs) {
        return json!({
            "copied": false,
            "error": format!("cp: cannot create directory {}: {}", q.q(dst_disp), os_strerror(&err)),
            "verbose": Value::Null,
        });
    }
    let verbose_line = if verbose {
        Value::String(format!("{} -> {}", q.q(src_disp), q.q(dst_disp)))
    } else {
        Value::Null
    };
    json!({
        "copied": true,
        "error": Value::Null,
        "verbose": verbose_line,
    })
}

fn copy_contents_sparse_aware(
    src_path: &Path,
    dst: &mut File,
    size: u64,
    blocks: u64,
) -> io::Result<()> {
    let mut src = File::open(src_path)?;
    let sparse = blocks.saturating_mul(512) < size;
    let mut buf = vec![0u8; COPY_BUFFER];
    let mut remaining = size;
    let mut wrote_trailing_hole = false;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = src.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        if sparse {
            for sub in slice.chunks(4096) {
                if sub.iter().all(|&b| b == 0) {
                    dst.seek(SeekFrom::Current(sub.len() as i64))?;
                    wrote_trailing_hole = true;
                } else {
                    dst.write_all(sub)?;
                    wrote_trailing_hole = false;
                }
            }
        } else {
            dst.write_all(slice)?;
            wrote_trailing_hole = false;
        }
        remaining -= n as u64;
    }
    if wrote_trailing_hole {
        dst.set_len(size)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn copy_one_file(
    src_abs: &str,
    src_disp: &str,
    dst_abs: &str,
    dst_disp: &str,
    mode: u32,
    size: u64,
    blocks: u64,
    atime_ns: i64,
    mtime_ns: i64,
    no_clobber: bool,
    update: bool,
    force: bool,
    preserve: bool,
    verbose: bool,
    utf8_locale: bool,
) -> Value {
    let q = QuoteStyle::from_utf8(utf8_locale);
    let src_p = Path::new(src_abs);
    let dst_p = Path::new(dst_abs);

    if no_clobber && lexists(dst_p) {
        return json!({"copied": false, "bytes": 0, "error": Value::Null, "verbose": Value::Null});
    }
    if update {
        if let Ok(dst_st) = fs::metadata(dst_p) {
            if stat_mtime_ns(&dst_st) >= mtime_ns {
                return json!({"copied": false, "bytes": 0, "error": Value::Null, "verbose": Value::Null});
            }
        }
    }
    let dst_st_l = fs::symlink_metadata(dst_p).ok();
    if let Some(ref st_l) = dst_st_l {
        if is_dir_mode(st_l.mode()) {
            return json!({
                "copied": false,
                "bytes": 0,
                "error": format!("cp: cannot overwrite directory {} with non-directory {}", q.q(dst_disp), q.q(src_disp)),
                "verbose": Value::Null,
            });
        }
    }

    let imode = mode & 0o7777;
    let open_dst = || {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(imode)
            .open(dst_p)
    };
    let mut dst_file = match open_dst() {
        Ok(f) => f,
        Err(err) => {
            if force && dst_st_l.is_some() {
                if let Err(err2) = fs::remove_file(dst_p) {
                    return json!({
                        "copied": false,
                        "bytes": 0,
                        "error": format!("cp: cannot create regular file {}: {}", q.q(dst_disp), os_strerror(&err2)),
                        "verbose": Value::Null,
                    });
                }
                match open_dst() {
                    Ok(f) => f,
                    Err(err2) => {
                        return json!({
                            "copied": false,
                            "bytes": 0,
                            "error": format!("cp: cannot create regular file {}: {}", q.q(dst_disp), os_strerror(&err2)),
                            "verbose": Value::Null,
                        });
                    }
                }
            } else {
                return json!({
                    "copied": false,
                    "bytes": 0,
                    "error": format!("cp: cannot create regular file {}: {}", q.q(dst_disp), os_strerror(&err)),
                    "verbose": Value::Null,
                });
            }
        }
    };

    if let Err(err) = copy_contents_sparse_aware(src_p, &mut dst_file, size, blocks) {
        return json!({
            "copied": false,
            "bytes": 0,
            "error": format!("cp: error reading {}: {}", q.q(src_disp), os_strerror(&err)),
            "verbose": Value::Null,
        });
    }
    if let Err(err) = dst_file.flush() {
        return json!({
            "copied": false,
            "bytes": 0,
            "error": format!("cp: error writing {}: {}", q.q(dst_disp), os_strerror(&err)),
            "verbose": Value::Null,
        });
    }
    if preserve {
        let _ = fs::set_permissions(dst_p, fs::Permissions::from_mode(imode));
        apply_file_times(&dst_file, atime_ns, mtime_ns);
    }
    drop(dst_file);

    let verbose_line = if verbose {
        Value::String(format!("{} -> {}", q.q(src_disp), q.q(dst_disp)))
    } else {
        Value::Null
    };
    json!({
        "copied": true,
        "bytes": size,
        "error": Value::Null,
        "verbose": verbose_line,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn copy_one_symlink(
    src_abs: &str,
    src_disp: &str,
    dst_abs: &str,
    dst_disp: &str,
    mtime_ns: i64,
    no_clobber: bool,
    update: bool,
    verbose: bool,
    utf8_locale: bool,
) -> Value {
    let q = QuoteStyle::from_utf8(utf8_locale);
    let src_p = Path::new(src_abs);
    let dst_p = Path::new(dst_abs);

    if no_clobber && lexists(dst_p) {
        return json!({"copied": false, "error": Value::Null, "verbose": Value::Null});
    }
    if update {
        if let Ok(dst_st) = fs::symlink_metadata(dst_p) {
            if stat_mtime_ns(&dst_st) >= mtime_ns {
                return json!({"copied": false, "error": Value::Null, "verbose": Value::Null});
            }
        }
    }
    let target = match fs::read_link(src_p) {
        Ok(t) => t,
        Err(err) => {
            return json!({
                "copied": false,
                "error": format!("cp: cannot read symbolic link {}: {}", q.q(src_disp), os_strerror(&err)),
                "verbose": Value::Null,
            });
        }
    };
    if let Ok(dst_st) = fs::symlink_metadata(dst_p) {
        if is_dir_mode(dst_st.mode()) {
            return json!({
                "copied": false,
                "error": format!("cp: cannot overwrite directory {} with non-directory {}", q.q(dst_disp), q.q(src_disp)),
                "verbose": Value::Null,
            });
        }
        if let Err(err) = fs::remove_file(dst_p) {
            return json!({
                "copied": false,
                "error": format!("cp: cannot create symbolic link {}: {}", q.q(dst_disp), os_strerror(&err)),
                "verbose": Value::Null,
            });
        }
    }
    if let Err(err) = symlink(&target, dst_p) {
        return json!({
            "copied": false,
            "error": format!("cp: cannot create symbolic link {}: {}", q.q(dst_disp), os_strerror(&err)),
            "verbose": Value::Null,
        });
    }
    let verbose_line = if verbose {
        Value::String(format!("{} -> {}", q.q(src_disp), q.q(dst_disp)))
    } else {
        Value::Null
    };
    json!({
        "copied": true,
        "error": Value::Null,
        "verbose": verbose_line,
    })
}

pub fn make_hardlink(
    canonical_abs: &str,
    dst_abs: &str,
    dst_disp: &str,
    utf8_locale: bool,
) -> Value {
    let q = QuoteStyle::from_utf8(utf8_locale);
    if canonical_abs == dst_abs {
        return json!({"error": Value::Null});
    }
    let dst_p = Path::new(dst_abs);
    if lexists(dst_p) {
        if let Err(err) = fs::remove_file(dst_p) {
            return json!({
                "error": format!("cp: cannot create link {}: {}", q.q(dst_disp), os_strerror(&err)),
            });
        }
    }
    if let Err(err) = fs::hard_link(canonical_abs, dst_p) {
        return json!({
            "error": format!("cp: cannot create link {}: {}", q.q(dst_disp), os_strerror(&err)),
        });
    }
    json!({"error": Value::Null})
}

pub fn apply_dir_metadata(dst_abs: &str, mode: u32, atime_ns: i64, mtime_ns: i64) -> Value {
    apply_path_metadata(Path::new(dst_abs), mode, atime_ns, mtime_ns, true);
    json!({"ok": true})
}
