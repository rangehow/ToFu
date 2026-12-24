//! Exact POSIX `shlex.split`, `shlex.quote`, `shlex.join`, `fnmatch`,
//! `os.path.normpath`, `os.path.realpath`, and `os.path.basename` helpers.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Exact port of Python's `shlex.split(s, comments=False, posix=True)`.
pub fn shlex_split(s: &str) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy)]
    enum Quote {
        Single,
        Double,
    }
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        while i < n && matches!(chars[i], ' ' | '\t' | '\r' | '\n') {
            i += 1;
        }
        if i >= n {
            break;
        }
        let mut token = String::new();
        let mut quote: Option<Quote> = None;
        while i < n {
            let ch = chars[i];
            match quote {
                None => {
                    if matches!(ch, ' ' | '\t' | '\r' | '\n') {
                        break;
                    } else if ch == '\\' {
                        i += 1;
                        if i >= n {
                            return Err("No escaped character".into());
                        }
                        token.push(chars[i]);
                        i += 1;
                    } else if ch == '\'' {
                        quote = Some(Quote::Single);
                        i += 1;
                    } else if ch == '"' {
                        quote = Some(Quote::Double);
                        i += 1;
                    } else {
                        token.push(ch);
                        i += 1;
                    }
                }
                Some(Quote::Single) => {
                    if ch == '\'' {
                        quote = None;
                    } else {
                        token.push(ch);
                    }
                    i += 1;
                }
                Some(Quote::Double) => {
                    if ch == '"' {
                        quote = None;
                        i += 1;
                    } else if ch == '\\' {
                        if i + 1 < n && matches!(chars[i + 1], '"' | '\\') {
                            token.push(chars[i + 1]);
                            i += 2;
                        } else {
                            token.push('\\');
                            i += 1;
                        }
                    } else {
                        token.push(ch);
                        i += 1;
                    }
                }
            }
        }
        if quote.is_some() {
            return Err("No closing quotation".into());
        }
        out.push(token);
    }
    Ok(out)
}

/// Exact port of Python's `shlex.quote(s)`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_owned()
    } else {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('\'');
        for ch in s.chars() {
            if ch == '\'' {
                out.push_str("'\"'\"'");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        out
    }
}

pub fn shlex_join<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|w| shlex_quote(w.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Exact port of POSIX `os.path.basename`.
pub fn posix_basename(path: &str) -> &str {
    match path.rfind('/') {
        Some(idx) => &path[idx + 1..],
        None => path,
    }
}

/// Exact port of POSIX `os.path.dirname`.
pub fn posix_dirname(path: &str) -> String {
    let Some(idx) = path.rfind('/') else {
        return String::new();
    };
    let head = &path[..idx + 1];
    let stripped = head.trim_end_matches('/');
    if stripped.is_empty() {
        head.to_owned()
    } else {
        stripped.to_owned()
    }
}

/// Exact port of POSIX `os.path.join(a, b)`.
pub fn posix_join(base: &str, path: &str) -> String {
    if path.starts_with('/') || base.is_empty() {
        path.to_owned()
    } else if base.ends_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// Exact port of Python's `posixpath.normpath`.
pub use tofu_bytes_util::posix_normpath;

/// Exact port of Python's `posixpath.realpath` (resolves symlinks along existing prefixes
/// while preserving nonexistent trailing components normalized cleanly).
pub fn posix_realpath(path: &str) -> String {
    let abs = if path.starts_with('/') {
        path.to_owned()
    } else {
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_owned());
        posix_join(&cwd, path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon.to_string_lossy().into_owned();
    }
    // Resolve iteratively like Python's posixpath._joinrealpath (handles broken/missing tails).
    resolve_realpath_iter(&abs)
}

fn resolve_realpath_iter(abs_path: &str) -> String {
    let mut seen: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let (resolved, _) = join_realpath("", abs_path, &mut seen);
    if resolved.is_empty() {
        "/".to_owned()
    } else {
        resolved
    }
}

fn join_realpath(
    base: &str,
    rest: &str,
    seen: &mut std::collections::HashMap<String, Option<String>>,
) -> (String, bool) {
    let mut path = base.to_owned();
    let mut remaining = rest;
    if remaining.starts_with('/') {
        remaining = remaining.trim_start_matches('/');
        path = "/".to_owned();
    }
    while !remaining.is_empty() {
        let (name, next_rest) = match remaining.find('/') {
            Some(pos) => (&remaining[..pos], &remaining[pos + 1..]),
            None => (remaining, ""),
        };
        remaining = next_rest;
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            if !path.is_empty() {
                let p = Path::new(&path);
                let parent = p
                    .parent()
                    .map(|par| par.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let cur_name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if cur_name == ".." {
                    path = posix_join(&path, "..");
                } else {
                    path = parent;
                }
            } else {
                path = "..".to_owned();
            }
            continue;
        }
        let newpath = posix_join(&path, name);
        let is_link = fs::symlink_metadata(&newpath)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            path = newpath;
            continue;
        }
        if let Some(cached) = seen.get(&newpath) {
            if let Some(target) = cached {
                path = target.clone();
                continue;
            }
            return (posix_join(&newpath, remaining), false);
        }
        seen.insert(newpath.clone(), None);
        let Ok(target) = fs::read_link(&newpath) else {
            path = newpath;
            continue;
        };
        let target_str = target.to_string_lossy().into_owned();
        let (resolved, ok) = join_realpath(&path, &target_str, seen);
        if !ok {
            return (posix_join(&resolved, remaining), false);
        }
        seen.insert(newpath, Some(resolved.clone()));
        path = resolved;
    }
    (path, true)
}

/// Convert a Rust byte offset inside `s` to a Python character offset.
pub fn byte_to_char_offset(s: &str, byte_idx: usize) -> usize {
    let mut end = byte_idx.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].chars().count()
}

/// Convert a Python character offset inside `s` to a Rust byte offset.
pub fn char_to_byte_offset(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map_or(s.len(), |(b, _)| b)
}

/// Exact port of Python's `fnmatch.fnmatchcase(name, pat)`.
///
/// Implemented directly without compiling a `regex::Regex` per call: linear
/// time in the common case, guaranteed `O(name.len() * pat.len())` worst-case
/// (never exponential), and zero heap allocations for ASCII inputs.
pub fn fnmatchcase(name: &str, pat: &str) -> bool {
    if name.is_ascii() && pat.is_ascii() {
        return fnmatch_bytes(name.as_bytes(), pat.as_bytes());
    }
    let name_chars: Vec<char> = name.chars().collect();
    let pat_chars: Vec<char> = pat.chars().collect();
    fnmatch_chars(&name_chars, &pat_chars)
}

fn fnmatch_bytes(name: &[u8], pat: &[u8]) -> bool {
    let (nlen, plen) = (name.len(), pat.len());
    let (mut ni, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ni = 0usize;

    while ni < nlen {
        if pi < plen {
            match pat[pi] {
                b'*' => {
                    while pi < plen && pat[pi] == b'*' {
                        pi += 1;
                    }
                    star_pi = Some(pi);
                    star_ni = ni;
                    continue;
                }
                b'?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                b'[' => {
                    if let Some((matched, next_pi)) = match_byte_class(pat, pi, name[ni]) {
                        if matched {
                            ni += 1;
                            pi = next_pi;
                            continue;
                        }
                    } else if name[ni] == b'[' {
                        // Unclosed `[` acts as a literal `[`.
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                lit if lit == name[ni] => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ni += 1;
            ni = star_ni;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < plen && pat[pi] == b'*' {
        pi += 1;
    }
    pi == plen
}

/// Match a `[...]` class starting at `pat[pi] == b'['`.
/// Returns `None` when `[` has no closing `]` (literal `[`), or
/// `Some((matched, next_pi))` otherwise.
fn match_byte_class(pat: &[u8], pi: usize, ch: u8) -> Option<(bool, usize)> {
    let plen = pat.len();
    let mut j = pi + 1;
    if j < plen && pat[j] == b'!' {
        j += 1;
    }
    if j < plen && pat[j] == b']' {
        j += 1;
    }
    while j < plen && pat[j] != b']' {
        j += 1;
    }
    if j >= plen {
        return None;
    }
    let slice = &pat[pi + 1..j];
    let (negated, members) = if slice.first() == Some(&b'!') {
        (true, &slice[1..])
    } else {
        (false, slice)
    };
    let mut hit = false;
    let mut k = 0usize;
    while k < members.len() {
        if k + 2 < members.len() && members[k + 1] == b'-' {
            let lo = members[k];
            let hi = members[k + 2];
            if lo > hi {
                return Some((false, j + 1));
            }
            if ch >= lo && ch <= hi {
                hit = true;
            }
            k += 3;
        } else {
            if members[k] == ch {
                hit = true;
            }
            k += 1;
        }
    }
    Some((if negated { !hit } else { hit }, j + 1))
}

fn fnmatch_chars(name: &[char], pat: &[char]) -> bool {
    let (nlen, plen) = (name.len(), pat.len());
    let (mut ni, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ni = 0usize;

    while ni < nlen {
        if pi < plen {
            match pat[pi] {
                '*' => {
                    while pi < plen && pat[pi] == '*' {
                        pi += 1;
                    }
                    star_pi = Some(pi);
                    star_ni = ni;
                    continue;
                }
                '?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_char_class(pat, pi, name[ni]) {
                        if matched {
                            ni += 1;
                            pi = next_pi;
                            continue;
                        }
                    } else if name[ni] == '[' {
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                lit if lit == name[ni] => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ni += 1;
            ni = star_ni;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < plen && pat[pi] == '*' {
        pi += 1;
    }
    pi == plen
}

fn match_char_class(pat: &[char], pi: usize, ch: char) -> Option<(bool, usize)> {
    let plen = pat.len();
    let mut j = pi + 1;
    if j < plen && pat[j] == '!' {
        j += 1;
    }
    if j < plen && pat[j] == ']' {
        j += 1;
    }
    while j < plen && pat[j] != ']' {
        j += 1;
    }
    if j >= plen {
        return None;
    }
    let slice = &pat[pi + 1..j];
    let (negated, members) = if slice.first() == Some(&'!') {
        (true, &slice[1..])
    } else {
        (false, slice)
    };
    let mut hit = false;
    let mut k = 0usize;
    while k < members.len() {
        if k + 2 < members.len() && members[k + 1] == '-' {
            let lo = members[k];
            let hi = members[k + 2];
            if lo > hi {
                return Some((false, j + 1));
            }
            if ch >= lo && ch <= hi {
                hit = true;
            }
            k += 3;
        } else {
            if members[k] == ch {
                hit = true;
            }
            k += 1;
        }
    }
    Some((if negated { !hit } else { hit }, j + 1))
}

/// Exact port of Python's `fnmatch.translate(pat)`.
pub fn fnmatch_translate(pat: &str) -> String {
    let chars: Vec<char> = pat.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut res = String::from("\\A");
    while i < n {
        let c = chars[i];
        i += 1;
        if c == '*' {
            while i < n && chars[i] == '*' {
                i += 1;
            }
            res.push_str(".*");
        } else if c == '?' {
            res.push('.');
        } else if c == '[' {
            let mut j = i;
            if j < n && chars[j] == '!' {
                j += 1;
            }
            if j < n && chars[j] == ']' {
                j += 1;
            }
            while j < n && chars[j] != ']' {
                j += 1;
            }
            if j >= n {
                res.push_str("\\[");
            } else {
                let mut stuff: String = chars[i..j].iter().collect();
                stuff = stuff.replace('\\', "\\\\");
                if stuff.starts_with('!') {
                    stuff = format!("^{}", &stuff[1..]);
                } else if stuff.starts_with('^') || stuff.starts_with('[') {
                    stuff = format!("\\{stuff}");
                }
                res.push('[');
                res.push_str(&stuff);
                res.push(']');
                i = j + 1;
            }
        } else {
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            res.push_str(&regex::escape(s));
        }
    }
    res.push_str("\\z");
    res
}

/// Clean lexical path join using `Component`s when needed.
pub fn expanduser_env(path: &str, home: Option<&str>) -> String {
    if path == "~" {
        if let Some(h) = home {
            return h.to_owned();
        }
    } else if let Some(rest) = path.strip_prefix("~/") {
        if let Some(h) = home {
            return posix_join(h, rest);
        }
    }
    let _ = PathBuf::new();
    let _ = Component::CurDir;
    path.to_owned()
}

pub fn lexists(path: &str) -> bool {
    !path.is_empty() && fs::symlink_metadata(path).is_ok()
}

fn has_glob_magic(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

/// Exact port of Python's `os.path.split(p)` for POSIX paths.
fn posix_split(p: &str) -> (&str, &str) {
    match p.rfind('/') {
        None => ("", p),
        Some(idx) => {
            let head = &p[..idx + 1];
            let tail = &p[idx + 1..];
            let trimmed = head.trim_end_matches('/');
            let head = if trimmed.is_empty() { head } else { trimmed };
            (head, tail)
        }
    }
}

/// Exact port of Python's `glob.glob(pathname, recursive=False)` for POSIX paths.
pub fn posix_glob(pathname: &str) -> Vec<String> {
    if pathname.is_empty() {
        return Vec::new();
    }
    let (dirname, basename) = posix_split(pathname);
    if !has_glob_magic(pathname) {
        if !basename.is_empty() {
            return if lexists(pathname) {
                vec![pathname.to_owned()]
            } else {
                Vec::new()
            };
        } else {
            return if Path::new(dirname).is_dir() {
                vec![pathname.to_owned()]
            } else {
                Vec::new()
            };
        }
    }
    if dirname.is_empty() {
        return glob_in_dir("", basename, false);
    }
    let dirs = if dirname != pathname && has_glob_magic(dirname) {
        posix_glob(dirname)
    } else {
        vec![dirname.to_owned()]
    };
    let mut out = Vec::new();
    for dir in dirs {
        if basename.is_empty() {
            if Path::new(&dir).is_dir() {
                out.push(if dir.ends_with('/') {
                    dir
                } else {
                    format!("{dir}/")
                });
            }
        } else if has_glob_magic(basename) {
            for name in glob_in_dir(&dir, basename, false) {
                out.push(posix_join(&dir, &name));
            }
        } else {
            let candidate = posix_join(&dir, basename);
            if lexists(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

fn glob_in_dir(dir: &str, pattern: &str, dironly: bool) -> Vec<String> {
    let read_target = if dir.is_empty() { "." } else { dir };
    let Ok(entries) = fs::read_dir(read_target) else {
        return Vec::new();
    };
    let allow_hidden = pattern.starts_with('.');
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !allow_hidden && name.starts_with('.') {
            continue;
        }
        if dironly && !entry.path().is_dir() {
            continue;
        }
        if fnmatchcase(&name, pattern) {
            out.push(name);
        }
    }
    out
}

fn read_git_metadata_file(path: &Path) -> Result<String, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Invalid Git workspace metadata: {}: {e}", path.display()))?;
    if content.len() > 8192 || content.trim().is_empty() {
        return Err(format!(
            "Invalid Git workspace metadata: {}",
            path.display()
        ));
    }
    Ok(content.trim().to_owned())
}

/// Mirror of `workspace_lease._binding_at_root` returning `(root, common_dir, git_dir)`.
fn binding_at_root(root: &str) -> Result<Option<(String, String, String)>, String> {
    let marker_str = posix_join(root, ".git");
    let marker = Path::new(&marker_str);
    let marker_lmeta = match fs::symlink_metadata(marker) {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(format!("Git marker unreadable: {marker_str}: {e}")),
    };
    let is_symlink = marker_lmeta.file_type().is_symlink();
    let marker_meta = if is_symlink {
        fs::metadata(marker).map_err(|_| format!("Broken Git directory pointer: {marker_str}"))?
    } else {
        marker_lmeta
    };
    let git_dir = if marker_meta.is_dir() {
        if is_symlink {
            posix_realpath(&marker_str)
        } else {
            marker_str.clone()
        }
    } else if marker_meta.is_file() {
        let pointer = read_git_metadata_file(marker)?;
        let Some(rel) = pointer.strip_prefix("gitdir: ") else {
            return Err(format!("Invalid Git directory pointer: {marker_str}"));
        };
        let joined = posix_join(root, rel);
        posix_realpath(&joined)
    } else {
        return Err(format!("Invalid Git workspace marker type: {marker_str}"));
    };
    if !Path::new(&git_dir).is_dir() {
        return Err(format!("Git directory is unavailable: {git_dir}"));
    }
    let common_file_str = posix_join(&git_dir, "commondir");
    let common_file = Path::new(&common_file_str);
    let common = match fs::symlink_metadata(common_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
        Err(e) => {
            return Err(format!(
                "Invalid Git common-directory pointer: {common_file_str}: {e}"
            ))
        }
        Ok(cm) => {
            let meta = if cm.file_type().is_symlink() {
                fs::metadata(common_file).map_err(|_| {
                    format!("Invalid Git common-directory pointer: {common_file_str}")
                })?
            } else {
                cm
            };
            if !meta.is_file() {
                return Err(format!(
                    "Invalid Git common-directory pointer: {common_file_str}"
                ));
            }
            let common_pointer = read_git_metadata_file(common_file)?;
            posix_realpath(&posix_join(&git_dir, &common_pointer))
        }
    };
    if !Path::new(&common).is_dir() {
        return Err(format!("Git common directory is unavailable: {common}"));
    }
    Ok(Some((root.to_owned(), common, git_dir)))
}

/// Mirror of `workspace_lease._checkout_chain`: outermost-first `(root, common_dir, git_dir)`.
pub fn checkout_chain(
    path: &str,
    home: Option<&str>,
) -> Result<Vec<(String, String, String)>, String> {
    let expanded = expanduser_env(path, home);
    let mut current = posix_realpath(&expanded);
    if !Path::new(&current).is_dir() {
        let parent = posix_dirname(&current);
        if !parent.is_empty() {
            current = parent;
        }
    }
    let mut chain = Vec::new();
    loop {
        if let Some(binding) = binding_at_root(&current)? {
            chain.push(binding);
        }
        let parent = posix_dirname(&current);
        if parent == current || parent.is_empty() {
            break;
        }
        current = parent;
    }
    chain.reverse();
    Ok(chain)
}

/// Mirror of `workspace_lease._checkout_binding`: innermost `(root, common_dir, git_dir)`.
pub fn checkout_binding(
    path: &str,
    home: Option<&str>,
) -> Result<Option<(String, String, String)>, String> {
    let expanded = expanduser_env(path, home);
    let mut current = posix_realpath(&expanded);
    if !Path::new(&current).is_dir() {
        let parent = posix_dirname(&current);
        if !parent.is_empty() {
            current = parent;
        }
    }
    loop {
        if let Some(binding) = binding_at_root(&current)? {
            return Ok(Some(binding));
        }
        let parent = posix_dirname(&current);
        if parent == current || parent.is_empty() {
            break;
        }
        current = parent;
    }
    Ok(None)
}

/// Mirror of `workspace_lease._checkout_identity`: innermost `(root, common_dir)`.
pub fn checkout_identity(
    path: &str,
    home: Option<&str>,
) -> Result<Option<(String, String)>, String> {
    Ok(checkout_binding(path, home)?.map(|(root, common, _)| (root, common)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shlex_and_fnmatch_work() {
        assert_eq!(
            shlex_split(r#"git commit -m "hello \"world\"" 'a b'"#).unwrap(),
            vec!["git", "commit", "-m", "hello \"world\"", "a b"]
        );
        assert_eq!(shlex_quote("a'b"), "'a'\"'\"'b'");
        assert_eq!(posix_normpath("/a/b/../c"), "/a/c");
        assert!(fnmatchcase("foo.pyc", "*.pyc"));
        assert!(!fnmatchcase("foo.py", "*.pyc"));
    }

    #[test]
    fn byte_to_char_offset_handles_non_boundary_utf8_cjk_and_emoji() {
        // 'a' (0..1), '中' (1..4), '🚀' (4..8), 'b' (8..9)
        let s = "a中🚀b";
        assert_eq!(byte_to_char_offset(s, 0), 0);
        assert_eq!(byte_to_char_offset(s, 1), 1);
        assert_eq!(byte_to_char_offset(s, 2), 1);
        assert_eq!(byte_to_char_offset(s, 3), 1);
        assert_eq!(byte_to_char_offset(s, 4), 2);
        assert_eq!(byte_to_char_offset(s, 5), 2);
        assert_eq!(byte_to_char_offset(s, 6), 2);
        assert_eq!(byte_to_char_offset(s, 7), 2);
        assert_eq!(byte_to_char_offset(s, 8), 3);
        assert_eq!(byte_to_char_offset(s, 9), 4);
        assert_eq!(byte_to_char_offset(s, 99), 4);
    }

    #[test]
    fn fnmatchcase_matches_translated_regex_across_edge_cases() {
        let cases = [
            ("foo.pyc", "*.pyc"),
            ("foo.py", "*.pyc"),
            ("a/b/c.rs", "**/*.rs"),
            ("a\nb", "a?b"),
            ("a\nb", "a*b"),
            ("abc", "a[bc]c"),
            ("adc", "a[!bc]c"),
            ("abc", "a[!bc]c"),
            ("a]c", "a[]]c"),
            ("a]c", "a[!]]c"),
            ("axc", "a[!]]c"),
            ("a-c", "a[-b]c"),
            ("a-c", "a[b-]c"),
            ("a[c", "a[c"),
            ("a\\c", r"a[\]c"),
            ("a^c", "a[^a]c"),
            ("a[c", "a[[a]c"),
            ("file_09.txt", "file_[0-9][0-9].txt"),
            ("file_ab.txt", "file_[0-9][0-9].txt"),
            ("中文_测试.rs", "中文_*.rs"),
            ("中文_测试.rs", "中文_??.rs"),
            ("aaaaaax", "*a*a*a*a*a*x"),
            ("aaaaaab", "*a*a*a*a*a*x"),
            ("", "*"),
            ("", "**"),
            ("", "?"),
        ];
        for (name, pat) in cases {
            let expected = regex::RegexBuilder::new(&fnmatch_translate(pat))
                .dot_matches_new_line(true)
                .build()
                .map(|re| re.is_match(name))
                .unwrap_or(false);
            assert_eq!(
                fnmatchcase(name, pat),
                expected,
                "mismatch for name={name:?}, pat={pat:?}"
            );
        }
    }
}
