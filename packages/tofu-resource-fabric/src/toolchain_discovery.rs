//! Shared workspace toolchain names and executable lookup. A demand check
//! consults PATH without starting tools or reading their account state.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

pub const TOOLCHAINS: &[(&str, &[&str], &[&str])] = &[
    ("python", &["python3", "python"], &["--version"]),
    ("uv", &["uv"], &["--version"]),
    ("node", &["node"], &["--version"]),
    ("npm", &["npm"], &["--version"]),
    ("git", &["git"], &["--version"]),
    ("cargo", &["cargo"], &["--version"]),
    ("rustc", &["rustc"], &["--version"]),
    ("java", &["java"], &["-version"]),
    ("docker", &["docker"], &["--version"]),
    ("cuda", &["nvcc"], &["--version"]),
];

pub fn find_program(program: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_on_path(program, cwd, &path)
}

fn find_on_path(program: &str, cwd: Option<&Path>, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(path) {
        let dir = match cwd {
            Some(cwd) if dir.is_relative() => cwd.join(dir),
            _ => dir,
        };
        for suffix in suffixes {
            let path = dir.join(format!("{program}{suffix}"));
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            return Some(path);
        }
    }
    None
}

pub fn check_home(
    required: &BTreeSet<String>,
    cwd: &Path,
    path: Option<&str>,
) -> Result<(), String> {
    let path = path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    let missing: Vec<_> = required
        .iter()
        .filter(|name| {
            !TOOLCHAINS.iter().any(|(toolchain, binaries, _)| {
                *toolchain == name.as_str()
                    && path.as_deref().is_some_and(|path| {
                        binaries
                            .iter()
                            .any(|bin| find_on_path(bin, Some(cwd), path).is_some())
                    })
            })
        })
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "node home lacks required runtime evidence: {}",
            missing.join(", ")
        ))
    }
}
