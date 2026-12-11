//! Publication of rendered artefacts: rustfmt for Rust outputs, then either a
//! freshness comparison (`--check`) or an atomic replace.
//!
//! Generated Rust is published in the form `cargo fmt` keeps, so a crate's
//! fmt gate and `--check` agree. rustfmt runs in the output's crate directory
//! (that selects the crate's toolchain override and any `rustfmt.toml`) with
//! the edition its `Cargo.toml` declares.

use std::borrow::Cow;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Output {
    /// Repository-relative (or explicit override) path.
    pub path: Cow<'static, str>,
    pub text: String,
}

impl Output {
    pub fn borrowed(path: &'static str, text: String) -> Self {
        Self {
            path: Cow::Borrowed(path),
            text,
        }
    }

    pub fn owned(path: String, text: String) -> Self {
        Self {
            path: Cow::Owned(path),
            text,
        }
    }
}

pub fn rustfmt(root: &Path, relative: &str, source: String) -> Result<String, String> {
    let output = root.join(relative);
    let crate_dir = output
        .ancestors()
        .skip(1)
        .find(|directory| directory.join("Cargo.toml").is_file())
        .ok_or_else(|| format!("{relative} is not inside a Cargo crate"))?;
    let edition = crate_edition(&crate_dir.join("Cargo.toml"))?;
    let mut child = Command::new(rustfmt_program())
        .args(["--edition", &edition, "--emit", "stdout"])
        .current_dir(crate_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("generated Rust needs rustfmt: {error}"))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || stdin.write_all(source.as_bytes()));
    let result = child
        .wait_with_output()
        .map_err(|error| format!("rustfmt failed for {relative}: {error}"))?;
    writer
        .join()
        .expect("rustfmt stdin writer")
        .map_err(|error| format!("rustfmt stdin for {relative}: {error}"))?;
    if !result.status.success() {
        return Err(format!(
            "rustfmt rejected generated Rust for {relative}: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    String::from_utf8(result.stdout).map_err(|error| format!("rustfmt output: {error}"))
}

/// Format multiple `(path, source)` Rust artefacts concurrently while
/// preserving deterministic order and first-error reporting.
pub fn rustfmt_all(root: &Path, items: Vec<(&'static str, String)>) -> Result<Vec<Output>, String> {
    if items.len() <= 1 {
        return items
            .into_iter()
            .map(|(path, source)| Ok(Output::borrowed(path, rustfmt(root, path, source)?)))
            .collect();
    }
    let results: Vec<Result<Output, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .into_iter()
            .map(|(path, source)| {
                scope.spawn(move || Ok(Output::borrowed(path, rustfmt(root, path, source)?)))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("rustfmt worker panicked".into()))
            })
            .collect()
    });
    results.into_iter().collect()
}

/// Format the selected entries in `outputs` concurrently in place while
/// preserving deterministic order and first-error reporting.
pub fn rustfmt_outputs(root: &Path, outputs: &mut [Output], paths: &[&str]) -> Result<(), String> {
    let mut selected: Vec<(usize, String, String)> = Vec::new();
    for (idx, output) in outputs.iter_mut().enumerate() {
        if paths.iter().any(|path| *path == output.path.as_ref()) {
            let source = std::mem::take(&mut output.text);
            selected.push((idx, output.path.to_string(), source));
        }
    }
    if selected.len() <= 1 {
        for (idx, path, source) in selected {
            outputs[idx].text = rustfmt(root, &path, source)?;
        }
        return Ok(());
    }
    let formatted: Vec<(usize, Result<String, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = selected
            .into_iter()
            .map(|(idx, path, source)| scope.spawn(move || (idx, rustfmt(root, &path, source))))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| (0, Err("rustfmt worker panicked".into())))
            })
            .collect()
    });
    for (idx, result) in formatted {
        outputs[idx].text = result?;
    }
    Ok(())
}

/// `RUSTFMT` when set, else the `rustfmt` beside the Cargo running this
/// binary (`cargo run` exports `CARGO`), else `rustfmt` from `PATH`.
fn rustfmt_program() -> PathBuf {
    if let Some(explicit) = std::env::var_os("RUSTFMT") {
        return PathBuf::from(explicit);
    }
    if let Some(cargo) = std::env::var_os("CARGO") {
        let sibling = Path::new(&cargo).with_file_name("rustfmt");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("rustfmt")
}

fn crate_edition(manifest: &Path) -> Result<String, String> {
    let text =
        fs::read_to_string(manifest).map_err(|error| format!("{}: {error}", manifest.display()))?;
    let mut in_package = false;
    let mut uses_workspace = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package {
            if let Some(value) = line.strip_prefix("edition") {
                let value = value.trim_start();
                if let Some(rest) = value.strip_prefix('.') {
                    let rest = rest.trim_start();
                    if let Some(rest) = rest.strip_prefix("workspace") {
                        if let Some(rest) = rest.trim_start().strip_prefix('=') {
                            if rest.trim() == "true" {
                                uses_workspace = true;
                                break;
                            }
                        }
                    }
                } else if let Some(value) = value.strip_prefix('=') {
                    let trimmed = value.trim();
                    if trimmed.starts_with('{') && trimmed.contains("workspace") {
                        uses_workspace = true;
                        break;
                    }
                    return Ok(trimmed.trim_matches('"').to_string());
                }
            }
        }
    }
    if uses_workspace {
        if let Some(parent) = manifest.parent() {
            for ancestor in parent.ancestors().skip(1) {
                let ws_manifest = ancestor.join("Cargo.toml");
                if !ws_manifest.is_file() {
                    continue;
                }
                if let Some(edition) = workspace_package_edition(&ws_manifest)? {
                    return Ok(edition);
                }
            }
        }
    }
    Err(format!("{}: no [package] edition", manifest.display()))
}

fn workspace_package_edition(manifest: &Path) -> Result<Option<String>, String> {
    let text =
        fs::read_to_string(manifest).map_err(|error| format!("{}: {error}", manifest.display()))?;
    let mut in_ws_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_ws_package = line == "[workspace.package]";
        } else if in_ws_package {
            if let Some(value) = line.strip_prefix("edition") {
                let value = value.trim_start();
                if let Some(value) = value.strip_prefix('=') {
                    return Ok(Some(value.trim().trim_matches('"').to_string()));
                }
            }
        }
    }
    Ok(None)
}

/// Stale repository-relative paths (`check`), or write every changed output
/// atomically and return the written paths.
pub fn publish(root: &Path, outputs: &[Output], check: bool) -> Result<Vec<String>, String> {
    let mut changed = Vec::new();
    for output in outputs {
        let path = root.join(output.path.as_ref());
        let current = fs::read(&path).ok();
        if current.as_deref() == Some(output.text.as_bytes()) {
            continue;
        }
        changed.push(output.path.to_string());
        if check {
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", output.path))?;
        }
        let temporary = path.with_file_name(format!(
            ".{}.publish-{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("output"),
            std::process::id()
        ));
        fs::write(&temporary, output.text.as_bytes())
            .and_then(|()| fs::rename(&temporary, &path))
            .map_err(|error| {
                let _ = fs::remove_file(&temporary);
                format!("{}: {error}", output.path)
            })?;
    }
    Ok(changed)
}
