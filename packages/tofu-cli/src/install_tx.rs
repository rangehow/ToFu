//! Transactional installer commit & candidate environment cleanup.
//!
//! Replaces `bootstrap_pkg/install_transaction.py` natively inside `tofu`.

use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COMMIT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn durable_replace(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    let seq = COMMIT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".install-commit-{}-{seq}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Atomically publish a verified candidate environment and its staged `.env`.
pub fn commit(root: &Path) -> Result<(), String> {
    let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let pointer = root.join(".tofu_env.json");
    let candidate = root.join(".tofu_env.pending.json");
    let configuration = root.join(".env");
    let staged_configuration = root.join(".tofu-env.pending");

    for path in [&pointer, &candidate, &configuration, &staged_configuration] {
        if is_symlink(path) {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(format!("Refusing symlink at installation commit: {name}"));
        }
    }

    let candidate_content = fs::read(&candidate).map_err(|e| e.to_string())?;
    let marker: Value = serde_json::from_slice(&candidate_content).map_err(|e| e.to_string())?;
    let env_prefix_str = marker
        .get("env_prefix")
        .and_then(Value::as_str)
        .ok_or_else(|| "Candidate environment is missing or outside this checkout".to_owned())?;
    let python_str = marker
        .get("python")
        .and_then(Value::as_str)
        .ok_or_else(|| "Candidate environment is missing or outside this checkout".to_owned())?;

    let environments = root.join(".tofu-envs");
    let prefix = fs::canonicalize(env_prefix_str)
        .map_err(|_| "Candidate environment is missing or outside this checkout".to_owned())?;
    let python = PathBuf::from(python_str);
    let python_parent_resolved = python.parent().and_then(|p| fs::canonicalize(p).ok());

    let valid = prefix != environments
        && prefix.starts_with(&environments)
        && prefix.is_dir()
        && python.is_absolute()
        && python_parent_resolved
            .as_ref()
            .is_some_and(|p| p.starts_with(&prefix))
        && python.is_file();
    if !valid {
        return Err("Candidate environment is missing or outside this checkout".into());
    }

    let previous = if configuration.exists() {
        Some(fs::read(&configuration).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let staged_bytes = fs::read(&staged_configuration).map_err(|e| e.to_string())?;
    durable_replace(&configuration, &staged_bytes).map_err(|e| e.to_string())?;

    if let Err(err) = durable_replace(&pointer, &candidate_content) {
        if let Some(prev) = previous {
            let _ = durable_replace(&configuration, &prev);
        } else {
            let _ = fs::remove_file(&configuration);
        }
        return Err(err.to_string());
    }

    let _ = fs::remove_file(&candidate);
    let _ = fs::remove_file(&staged_configuration);
    Ok(())
}

/// Reclaim unpublished candidate environments under the checkout install lock.
pub fn discard_candidates(root: &Path, candidates: &[PathBuf]) -> Result<(), String> {
    let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let environments = root.join(".tofu-envs");
    let pointer = root.join(".tofu_env.json");

    if is_symlink(&pointer) {
        return Err("Refusing cleanup with a symlinked environment marker".into());
    }

    let mut selected: Vec<PathBuf> = Vec::new();
    if pointer.exists() {
        let bytes = fs::read(&pointer).map_err(|e| e.to_string())?;
        let marker: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Cannot prove selected environment ownership".to_owned())?;
        let Some(obj) = marker.as_object() else {
            return Err("Cannot prove selected environment ownership".into());
        };
        for key in ["env_prefix", "python"] {
            if let Some(raw) = obj
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let path = PathBuf::from(raw);
                if !path.is_absolute() {
                    return Err("Cannot prove selected environment ownership".into());
                }
                if key == "env_prefix" {
                    selected.push(fs::canonicalize(&path).unwrap_or(path));
                } else {
                    let parent = path
                        .parent()
                        .and_then(|p| fs::canonicalize(p).ok())
                        .unwrap_or_else(|| path.parent().unwrap_or(Path::new("/")).to_path_buf());
                    if let Some(name) = path.file_name() {
                        selected.push(parent.join(name));
                    } else {
                        selected.push(parent);
                    }
                }
            }
        }
        if selected.is_empty() {
            return Err("Cannot prove selected environment ownership".into());
        }
    }

    // Validate every candidate before deleting any.
    let mut validated: Vec<PathBuf> = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if is_symlink(candidate) {
            return Err("Refusing cleanup outside candidate environments".into());
        }
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            return Err("Refusing cleanup outside candidate environments".into());
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err("Refusing cleanup outside candidate environments".into());
        }
        let Some(parent_resolved) = candidate.parent().and_then(|p| fs::canonicalize(p).ok())
        else {
            return Err("Refusing cleanup outside candidate environments".into());
        };
        if parent_resolved != environments {
            return Err("Refusing cleanup outside candidate environments".into());
        }
        validated.push(parent_resolved.join(name));
    }

    for candidate in validated {
        if selected
            .iter()
            .any(|path| path == &candidate || path.starts_with(&candidate))
        {
            continue;
        }
        if candidate.exists() {
            fs::remove_dir_all(&candidate).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// CLI entrypoint for `tofu install tx <commit|discard> ...`.
pub fn run_cli(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("Usage: tofu install tx <commit|discard> --root PATH [CANDIDATES...]");
        return 2;
    };
    let rest = &args[1..];
    let mut root: Option<PathBuf> = None;
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                let Some(val) = rest.get(i + 1) else {
                    eprintln!("error: --root requires a path");
                    return 2;
                };
                root = Some(PathBuf::from(val));
                i += 2;
            }
            s if s.starts_with("--root=") => {
                root = Some(PathBuf::from(&s["--root=".len()..]));
                i += 1;
            }
            "--" => {
                positional.extend(rest[i + 1..].iter().map(PathBuf::from));
                break;
            }
            other => {
                positional.push(PathBuf::from(other));
                i += 1;
            }
        }
    }
    let root = root.unwrap_or_else(|| crate::resolve_project_root(None));
    let res = match sub {
        "commit" => commit(&root),
        "discard" => discard_candidates(&root, &positional),
        other => {
            eprintln!("error: unknown tx subcommand `{other}`");
            return 2;
        }
    };
    match res {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_candidate(root: &Path) -> PathBuf {
        let prefix = root.join(".tofu-envs/new");
        fs::create_dir_all(&prefix).unwrap();
        let py = prefix.join("python");
        fs::write(&py, "interpreter").unwrap();
        fs::write(root.join(".env"), "TOFU_PERSONAL_STORAGE_BACKEND=tofudb\n").unwrap();
        fs::write(root.join(".tofu_env.json"), "old environment").unwrap();
        fs::write(
            root.join(".tofu-env.pending"),
            "TOFU_PERSONAL_STORAGE_BACKEND=tofudb\nPORT=15000\n",
        )
        .unwrap();
        fs::write(
            root.join(".tofu_env.pending.json"),
            json!({"env_prefix": prefix.to_string_lossy(), "python": py.to_string_lossy()})
                .to_string(),
        )
        .unwrap();
        prefix
    }

    #[test]
    fn commit_and_discard_protect_selected_env() {
        let dir = std::env::temp_dir().join(format!("tofu-cli-tx-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let selected = make_candidate(&dir);
        commit(&dir).unwrap();
        assert!(!dir.join(".tofu_env.pending.json").exists());
        assert!(fs::read_to_string(dir.join(".env"))
            .unwrap()
            .contains("PORT=15000"));

        let failed = selected.parent().unwrap().join("uv.failed");
        fs::create_dir_all(&failed).unwrap();
        discard_candidates(&dir, &[failed.clone(), selected.clone()]).unwrap();
        assert!(!failed.exists());
        assert!(selected.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }
}
