//! Pure cross-platform Windows verbatim-path normalization and POSIX relative joins.
//!
//! Shared leaf helpers used by `tofu-manager`, `tofu-front-host`, and CLI tools
//! without coupling HTTP front-door crates to the lifecycle supervisor.

use std::path::{Path, PathBuf};

/// Strip the Windows verbatim drive prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) produced by
/// `std::fs::canonicalize`, leaving all other paths untouched.
pub fn normalize_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        normalize_windows_verbatim(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Pure helper usable in cross-platform tests on any host OS.
pub fn normalize_windows_verbatim(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path
}

/// `std::fs::canonicalize` with Windows `\\?\` verbatim drive normalization.
pub fn canonical_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path(resolved)
}

/// Join a POSIX-style slash-separated relative path onto `base` component by
/// component so Windows verbatim (`\\?\`) paths never receive literal `/`
/// separators (which the NT kernel rejects with `ERROR_INVALID_NAME`).
pub fn join_posix_rel(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in relative.split('/') {
        if !segment.is_empty() && segment != "." {
            path.push(segment);
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_verbatim_prefixes_and_joins_posix_segments() {
        assert_eq!(
            normalize_windows_verbatim(PathBuf::from(r"\\?\C:\Users\tofu\data")),
            PathBuf::from(r"C:\Users\tofu\data")
        );
        assert_eq!(
            normalize_windows_verbatim(PathBuf::from(r"\\?\UNC\srv\share\a")),
            PathBuf::from(r"\\srv\share\a")
        );
        assert_eq!(
            normalize_windows_verbatim(PathBuf::from("/var/lib/tofu")),
            PathBuf::from("/var/lib/tofu")
        );
        assert_eq!(
            join_posix_rel(Path::new("/srv/static"), "./assets/app.js"),
            Path::new("/srv/static").join("assets").join("app.js")
        );
    }
}
