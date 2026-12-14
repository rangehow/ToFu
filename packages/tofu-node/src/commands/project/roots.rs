use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::semantics::*;

// Symlink hops before a path is taken literally (Linux MAXSYMLINKS).
pub(super) const SYMLINK_HOPS: u32 = 40;

// ── Roots & path validation ─────────────────────────────────────────

pub(crate) struct Root {
    pub name: String,
    pub path: PathBuf,
}

/// This node's OWN declared share roots (config `share_roots`), real paths.
pub(crate) fn declared_roots() -> Vec<Root> {
    crate::config::share_roots()
        .iter()
        .filter_map(|row| {
            let row = row.as_object()?;
            let path = row.get("path").filter(|p| truthy(Some(p)))?;
            let name = row
                .get("name")
                .filter(|n| truthy(Some(n)))
                .map(py_str)
                .unwrap_or_default();
            Some(Root {
                name,
                path: realpath(&crate::config::expand_user(&py_str(path))),
            })
        })
        .collect()
}

/// Python `os.path.realpath` (non-strict): symlinks resolved, a missing tail
/// kept literally, `..` applied to the resolved prefix.
pub(crate) fn realpath(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut resolved = PathBuf::new();
    let mut hops = SYMLINK_HOPS;
    resolve_into(&mut resolved, &absolute, &mut hops);
    resolved
}

pub(super) fn resolve_into(resolved: &mut PathBuf, path: &Path, hops: &mut u32) {
    if path.has_root() {
        resolved.clear();
    }
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                let candidate = resolved.join(name);
                match fs::read_link(&candidate) {
                    Ok(target) if *hops > 0 => {
                        *hops -= 1;
                        resolve_into(resolved, &target, hops);
                    }
                    _ => *resolved = candidate,
                }
            }
        }
    }
}

/// True when `target` is `root` itself or lives beneath it (whole components).
pub(crate) fn is_within(root: &Path, target: &Path) -> bool {
    target.starts_with(root)
}

/// Lexical `os.path.normpath` of an absolute path.
pub(super) fn normpath(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(super) fn rel_text(value: Option<&Value>) -> String {
    let text = value.and_then(Value::as_str).unwrap_or("").trim();
    if text.is_empty() {
        ".".into()
    } else {
        text.into()
    }
}

pub(super) fn is_absolute_spelling(rel: &str) -> bool {
    Path::new(rel).is_absolute()
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.chars().nth(1) == Some(':')
}

/// Resolve (root name, root-relative path) to (root real path, target real path).
pub(super) fn resolve_in(
    roots: &[Root],
    root_name: Option<&Value>,
    rel: Option<&Value>,
) -> Result<(PathBuf, PathBuf), String> {
    if roots.is_empty() {
        return Err("no share_roots declared in the agent config — project commands are disabled on this machine".into());
    }
    let empty = Value::String(String::new());
    let root_name = root_name.unwrap_or(&empty);
    let Some(root) = roots
        .iter()
        .find(|r| root_name.as_str() == Some(r.name.as_str()))
    else {
        let names: Vec<String> = roots
            .iter()
            .map(|r| {
                if r.name.is_empty() {
                    r.path.display().to_string()
                } else {
                    r.name.clone()
                }
            })
            .collect();
        return Err(format!(
            "unknown share root {} (declared: {})",
            py_repr_value(Some(root_name)),
            names.join(", ")
        ));
    };
    let rel = rel_text(rel);
    if is_absolute_spelling(&rel) {
        return Err(format!(
            "path must be root-relative, got absolute: {}",
            py_repr(&rel)
        ));
    }
    let target = realpath(&root.path.join(&rel));
    if !is_within(&root.path, &target) {
        return Err(format!(
            "path escapes share root {}: {}",
            py_repr_value(Some(root_name)),
            py_repr(&rel)
        ));
    }
    Ok((root.path.clone(), target))
}

#[cfg(test)]
thread_local! {
    static TEST_ROOTS: std::cell::RefCell<Option<Vec<(String, PathBuf)>>> = const { std::cell::RefCell::new(None) };
}

/// Tests declare their share roots per thread instead of through the config file.
#[cfg(test)]
pub(crate) fn set_test_roots(roots: Option<Vec<(String, PathBuf)>>) {
    TEST_ROOTS.with(|cell| *cell.borrow_mut() = roots);
}

pub(super) fn current_roots() -> Vec<Root> {
    #[cfg(test)]
    if let Some(roots) = TEST_ROOTS.with(|cell| cell.borrow().clone()) {
        return roots
            .into_iter()
            .map(|(name, path)| Root {
                name,
                path: realpath(&path),
            })
            .collect();
    }
    declared_roots()
}

pub(crate) fn resolve(params: &Value, rel: Option<&Value>) -> Result<(PathBuf, PathBuf), String> {
    resolve_in(&current_roots(), params.get("root"), rel)
}

/// Real path of a local path that lies inside a declared share root.
///
/// The desktop file reads resolve through this on every permission tier, so
/// `..`, `~`, absolute paths and symlinks cannot reach outside the shared
/// folders; with no share roots, local file reads are disabled.
pub(crate) fn shared_path(raw: Option<&Value>) -> Result<PathBuf, String> {
    shared_path_in(&current_roots(), raw)
}

pub(super) fn shared_path_in(roots: &[Root], raw: Option<&Value>) -> Result<PathBuf, String> {
    if roots.is_empty() {
        return Err("no shared folders are declared in the agent config (share_roots) — local file reads are disabled on this machine".into());
    }
    let path = raw
        .filter(|v| truthy(Some(v)))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let target = (!path.is_empty()).then(|| realpath(&crate::config::expand_user(&path)));
    match target {
        Some(target) if roots.iter().any(|r| is_within(&r.path, &target)) => Ok(target),
        _ => {
            let shared: Vec<String> = roots.iter().map(|r| r.path.display().to_string()).collect();
            Err(format!(
                "path is outside the shared folders: {} (shared folders: {})",
                py_repr(&path),
                shared.join(", ")
            ))
        }
    }
}
