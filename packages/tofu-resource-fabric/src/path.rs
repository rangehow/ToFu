//! Absolute resource roots and logical relative paths.
//!
//! Logical paths never touch the local filesystem. Resolution is string
//! arithmetic over a declared root, followed by a traversal check. That keeps
//! the same absolute path on two different nodes distinct: the binding identity
//! (node + resource + filesystem) is part of every resolution and version token.

use crate::error::{codes, FabricError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootPlatform {
    Posix,
    Windows,
}

/// A root advertised by a resource. It is not opened by this crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPath {
    pub path: String,
    pub platform: RootPlatform,
}

impl RootPath {
    pub fn parse(path: impl Into<String>) -> Result<Self> {
        let path = path.into();
        let platform = if path.starts_with('/') {
            RootPlatform::Posix
        } else if is_windows_drive(&path) {
            RootPlatform::Windows
        } else {
            return Err(FabricError::new(
                codes::PATH_INVALID,
                format!("resource root {path:?} must be absolute"),
            ));
        };
        if path.len() > 4096 {
            return Err(FabricError::new(
                codes::PATH_INVALID,
                "resource root is longer than 4096 bytes",
            ));
        }
        if path.bytes().any(|byte| byte == 0 || byte < 0x20) {
            return Err(FabricError::new(
                codes::PATH_INVALID,
                "resource root contains a control byte",
            ));
        }
        let normalized = path.replace('\\', "/");
        for part in normalized.split('/') {
            if part == ".." {
                return Err(FabricError::new(
                    codes::PATH_INVALID,
                    "resource root must not contain '..'",
                ));
            }
        }
        Ok(Self { path, platform })
    }

    pub fn separator(&self) -> char {
        match self.platform {
            RootPlatform::Posix => '/',
            RootPlatform::Windows => '\\',
        }
    }

    /// Join an already-normalized relative path. An empty relative path is the
    /// root itself.
    pub fn join(&self, relative: &str) -> Result<String> {
        let relative = normalize_relative(relative)?;
        if relative.is_empty() {
            return Ok(self.path.clone());
        }
        let separator = self.separator();
        let mut out = self.path.trim_end_matches(['/', '\\']).to_string();
        out.push(separator);
        out.push_str(&relative.replace('/', &separator.to_string()));
        Ok(out)
    }
}

fn is_windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// Normalize a workspace-relative path to `/`-separated form.
///
/// Rules: backslashes are separators; `.` components disappear; `..` is refused
/// (never silently clamped); absolute paths and drive prefixes are refused; NUL
/// and control bytes are refused. An empty result means the workspace root.
pub fn normalize_relative(text: &str) -> Result<String> {
    if text.len() > 4096 {
        return Err(FabricError::new(
            codes::PATH_INVALID,
            "logical path is longer than 4096 bytes",
        ));
    }
    if text
        .bytes()
        .any(|byte| byte == 0 || (byte < 0x20 && byte != b'\t'))
    {
        return Err(FabricError::new(
            codes::PATH_INVALID,
            "logical path contains a control byte",
        ));
    }
    let replaced = text.replace('\\', "/");
    if replaced.starts_with('/') {
        return Err(FabricError::new(
            codes::PATH_INVALID,
            "logical path must be workspace-relative, not absolute",
        ));
    }
    if is_windows_drive(&replaced) {
        return Err(FabricError::new(
            codes::PATH_INVALID,
            "logical path must not carry a drive prefix",
        ));
    }
    let mut parts = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                return Err(FabricError::new(
                    codes::PATH_ESCAPE,
                    format!("logical path {text:?} escapes its workspace root"),
                ))
            }
            other => {
                if other.contains(':') {
                    return Err(FabricError::new(
                        codes::PATH_INVALID,
                        format!("logical path component {other:?} contains ':'"),
                    ));
                }
                parts.push(other);
            }
        }
    }
    Ok(parts.join("/"))
}

/// True when `path` is `prefix` or below it, comparing whole components.
pub fn component_prefix_covers(prefix: &str, path: &str) -> Result<bool> {
    let prefix = normalize_relative(prefix)?;
    let path = normalize_relative(path)?;
    if prefix.is_empty() {
        return Ok(true);
    }
    if path == prefix {
        return Ok(true);
    }
    let mut prefix_parts = prefix.split('/');
    let mut path_parts = path.split('/');
    loop {
        match (prefix_parts.next(), path_parts.next()) {
            (Some(want), Some(got)) if want == got => continue,
            (None, _) => return Ok(true),
            _ => return Ok(false),
        }
    }
}

impl fmt::Display for RootPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_separators_and_dot_components() {
        assert_eq!(normalize_relative("./a//b/./c").unwrap(), "a/b/c");
        assert_eq!(normalize_relative("a\\b\\c").unwrap(), "a/b/c");
        assert_eq!(normalize_relative("").unwrap(), "");
    }

    #[test]
    fn refuses_traversal_and_absolute_paths() {
        for (bad, expected_code) in [
            ("../etc/passwd", codes::PATH_ESCAPE),
            ("a/../../b", codes::PATH_ESCAPE),
            ("/etc/passwd", codes::PATH_INVALID),
            ("C:/Windows", codes::PATH_INVALID),
            ("a\0b", codes::PATH_INVALID),
        ] {
            let err = normalize_relative(bad).expect_err(&format!("{bad:?} must be refused"));
            assert_eq!(err.code, expected_code, "{bad:?}");
        }
    }

    #[test]
    fn joins_posix_and_windows_roots() {
        let posix = RootPath::parse("/projects/backend").unwrap();
        assert_eq!(
            posix.join("src/main.py").unwrap(),
            "/projects/backend/src/main.py"
        );
        assert_eq!(posix.join("").unwrap(), "/projects/backend");
        let windows = RootPath::parse(r"C:\projects\frontend").unwrap();
        assert_eq!(
            windows.join("src/app.ts").unwrap(),
            r"C:\projects\frontend\src\app.ts"
        );
    }

    #[test]
    fn prefix_matching_is_componentwise() {
        assert!(component_prefix_covers("src", "src/main.py").unwrap());
        assert!(!component_prefix_covers("src", "src2/main.py").unwrap());
        assert!(component_prefix_covers("", "anything").unwrap());
    }
}
