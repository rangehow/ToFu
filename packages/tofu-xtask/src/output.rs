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
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

fn resolve_repo_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty() {
        return Err("refusing empty output path".into());
    }
    let rel = Path::new(relative);
    let mut has_normal = false;
    for component in rel.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "refusing output path outside repository root: {relative:?}"
                ));
            }
        }
    }
    if !has_normal {
        return Err(format!(
            "refusing output path without a file component: {relative:?}"
        ));
    }
    Ok(root.join(rel))
}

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
    let output = resolve_repo_path(root, relative)?;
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
        let path = resolve_repo_path(root, output.path.as_ref())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_mode_detects_missing_and_drifted_files_without_writing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("gen")).unwrap();
        fs::write(root.join("gen/fresh.txt"), "same\n").unwrap();
        fs::write(root.join("gen/drifted.txt"), "old\n").unwrap();

        let outputs = vec![
            Output::borrowed("gen/fresh.txt", "same\n".into()),
            Output::borrowed("gen/drifted.txt", "new\n".into()),
            Output::owned("gen/nested/missing.txt".into(), "created\n".into()),
        ];

        let stale = publish(root, &outputs, true).expect("check succeeds");
        assert_eq!(stale, vec!["gen/drifted.txt", "gen/nested/missing.txt"]);
        assert_eq!(
            fs::read_to_string(root.join("gen/drifted.txt")).unwrap(),
            "old\n",
            "check mode must not overwrite drifted files"
        );
        assert!(
            !root.join("gen/nested/missing.txt").exists(),
            "check mode must not create missing files"
        );
    }

    #[test]
    fn write_mode_publishes_atomically_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let outputs = vec![
            Output::borrowed("a/one.txt", "alpha\n".into()),
            Output::owned("a/sub/two.txt".into(), "beta\n".into()),
        ];

        let written = publish(root, &outputs, false).expect("first write");
        assert_eq!(written, vec!["a/one.txt", "a/sub/two.txt"]);
        assert_eq!(
            fs::read_to_string(root.join("a/one.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("a/sub/two.txt")).unwrap(),
            "beta\n"
        );

        // No temporary `.publish-*` files remain beside written outputs.
        for subdir in [root.join("a"), root.join("a/sub")] {
            for entry in fs::read_dir(&subdir).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    !name.contains(".publish-"),
                    "leftover atomic temp file: {name}"
                );
            }
        }

        // Second write and check pass must both report zero changes.
        assert!(publish(root, &outputs, false)
            .expect("idempotent write")
            .is_empty());
        assert!(publish(root, &outputs, true)
            .expect("fresh check")
            .is_empty());

        // Mutating one output only rewrites that output.
        let updated = vec![
            Output::borrowed("a/one.txt", "alpha\n".into()),
            Output::owned("a/sub/two.txt".into(), "gamma\n".into()),
        ];
        assert_eq!(
            publish(root, &updated, false).expect("selective update"),
            vec!["a/sub/two.txt"]
        );
        assert_eq!(
            fs::read_to_string(root.join("a/sub/two.txt")).unwrap(),
            "gamma\n"
        );
    }

    #[test]
    fn publish_and_rustfmt_refuse_path_traversal_and_absolute_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("escaped.txt");

        for bad in [
            "../escaped.txt",
            "nested/../../escaped.txt",
            "/tmp/absolute-escape.txt",
            "",
            ".",
        ] {
            let err =
                publish(&root, &[Output::owned(bad.into(), "evil".into())], false).unwrap_err();
            assert!(
                err.contains("refusing"),
                "expected refusal for {bad:?}, got: {err}"
            );
            let check_err =
                publish(&root, &[Output::owned(bad.into(), "evil".into())], true).unwrap_err();
            assert!(
                check_err.contains("refusing"),
                "expected check refusal for {bad:?}, got: {check_err}"
            );
            let fmt_err = rustfmt(&root, bad, "fn main() {}\n".into()).unwrap_err();
            assert!(
                fmt_err.contains("refusing"),
                "expected rustfmt refusal for {bad:?}, got: {fmt_err}"
            );
        }
        assert!(
            !outside.exists(),
            "path traversal must not write outside root"
        );
    }

    #[test]
    fn crate_edition_resolves_explicit_and_workspace_inherited_editions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\n[workspace.package]\nedition = \"2021\"\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("direct")).unwrap();
        fs::write(
            root.join("direct/Cargo.toml"),
            "[package]\nname = \"direct\"\nedition = \"2024\"\n",
        )
        .unwrap();
        assert_eq!(
            crate_edition(&root.join("direct/Cargo.toml")).unwrap(),
            "2024"
        );

        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(
            root.join("a/Cargo.toml"),
            "[package]\nname = \"a\"\nedition.workspace = true\n",
        )
        .unwrap();
        assert_eq!(crate_edition(&root.join("a/Cargo.toml")).unwrap(), "2021");

        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(
            root.join("b/Cargo.toml"),
            "[package]\nname = \"b\"\nedition = { workspace = true }\n",
        )
        .unwrap();
        assert_eq!(crate_edition(&root.join("b/Cargo.toml")).unwrap(), "2021");

        fs::create_dir_all(root.join("missing")).unwrap();
        fs::write(
            root.join("missing/Cargo.toml"),
            "[package]\nname = \"missing\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let err = crate_edition(&root.join("missing/Cargo.toml")).unwrap_err();
        assert!(
            err.contains("no [package] edition"),
            "unexpected missing-edition error: {err}"
        );
    }

    #[test]
    fn rustfmt_helpers_format_in_order_and_reject_non_crate_or_bad_syntax() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        let err = rustfmt(root, "orphan/src/lib.rs", "pub fn f(){}\n".into()).unwrap_err();
        assert_eq!(err, "orphan/src/lib.rs is not inside a Cargo crate");

        fs::create_dir_all(root.join("pkg/src")).unwrap();
        fs::write(
            root.join("pkg/Cargo.toml"),
            "[package]\nname = \"pkg\"\nedition = \"2021\"\n",
        )
        .unwrap();

        let formatted = rustfmt_all(
            root,
            vec![
                ("pkg/src/a.rs", "pub fn   a( )->usize{1}\n".into()),
                ("pkg/src/b.rs", "pub fn   b( )->usize{2}\n".into()),
            ],
        )
        .expect("rustfmt_all formats valid Rust");
        assert_eq!(formatted.len(), 2);
        assert_eq!(formatted[0].path, "pkg/src/a.rs");
        assert_eq!(formatted[0].text, "pub fn a() -> usize {\n    1\n}\n");
        assert_eq!(formatted[1].path, "pkg/src/b.rs");
        assert_eq!(formatted[1].text, "pub fn b() -> usize {\n    2\n}\n");

        let mut mixed = vec![
            Output::borrowed("pkg/src/c.rs", "pub fn   c(){}\n".into()),
            Output::borrowed("pkg/README.md", "untouched   text\n".into()),
            Output::borrowed("pkg/src/d.rs", "pub fn   d(){}\n".into()),
        ];
        rustfmt_outputs(root, &mut mixed, &["pkg/src/c.rs", "pkg/src/d.rs"])
            .expect("rustfmt_outputs formats selected paths");
        assert_eq!(mixed[0].text, "pub fn c() {}\n");
        assert_eq!(mixed[1].text, "untouched   text\n");
        assert_eq!(mixed[2].text, "pub fn d() {}\n");

        let syntax_err = rustfmt(root, "pkg/src/broken.rs", "pub fn (".into()).unwrap_err();
        assert!(
            syntax_err.contains("rustfmt rejected generated Rust for pkg/src/broken.rs"),
            "unexpected syntax error: {syntax_err}"
        );
    }
}
