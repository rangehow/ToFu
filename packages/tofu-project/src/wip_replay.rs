//! `tofu-project-cli wip-replay`: replay a `refs/wip/...` snapshot onto the current working tree.
//!
//! Problem: a `wip-snapshot` commit (parent = base HEAD, tree = tracked + untracked working
//! state) must be re-applied after `HEAD` moved or the checkout was reset, without `git stash
//! pop` / `git checkout` (which overwrite or reset) and without losing edits made meanwhile.
//! Decision: build the current working state `W` as a tree in a private scratch index (as
//! `wip-snapshot` does) and wrap it in an unreferenced commit; ask `git merge-tree --write-tree
//! --merge-base=<snapshot parent> W <snapshot>` for the 3-way result `R` (pure object writes,
//! no refs/index/worktree access); any conflict -> report the paths and change nothing. A clean
//! `R` is applied as the `W -> R` file delta only (never `reset`/`checkout`/`stash`/`clean`);
//! files outside the delta, the checkout's index, `HEAD`, and every ref are never written. Paths
//! the delta would create over an existing on-disk entry that `W` does not track (ignored
//! files, a file where a parent directory is needed, symlinked parents) block the replay.
//! The delta is applied with an in-memory undo log, so any I/O failure restores every touched
//! path before returning non-zero. Re-running after success is a no-op (`already_applied`):
//! `W` already contains the snapshot's changes, so `W -> R` is empty.
//! Alternatives considered: `git stash apply`/`git checkout <ref> -- .` (overwrite dirty files,
//! rewrite the index); `git apply --3way` (writes index, leaves conflict markers half-applied);
//! `git merge --no-commit` (needs a clean worktree, moves the index and `MERGE_HEAD`).

use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn create_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let resolved = link.parent().map(|p| p.join(target));
        if resolved.as_deref().is_some_and(Path::is_dir) {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are unsupported on this platform",
        ))
    }
}

fn file_mode(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

fn apply_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

use serde_json::{json, Value};

use crate::wip_snapshot::{split_nul, Git, ScratchIndex, COMMIT_IDENTITY};

#[derive(Debug, Default)]
pub struct WipReplayOptions {
    pub checkout: Option<PathBuf>,
    pub reference: String,
    pub dry_run: bool,
}

/// Parse `<refs/wip/...> [--into <CHECKOUT>] [--dry-run]`.
pub fn parse_args(args: &[String]) -> Result<WipReplayOptions, String> {
    let mut options = WipReplayOptions::default();
    let mut reference = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--into" => {
                let value = iter.next().ok_or("wip-replay --into requires a value")?;
                if options.checkout.replace(PathBuf::from(value)).is_some() {
                    return Err("duplicate wip-replay option: --into".into());
                }
            }
            "--dry-run" => {
                if std::mem::replace(&mut options.dry_run, true) {
                    return Err("duplicate wip-replay option: --dry-run".into());
                }
            }
            option if option.starts_with("--") => {
                return Err(format!("unexpected wip-replay option: {option}"));
            }
            value => {
                if reference.replace(value.to_string()).is_some() {
                    return Err("wip-replay takes exactly one ref".into());
                }
            }
        }
    }
    options.reference = reference.ok_or("wip-replay requires a refs/wip/... ref")?;
    Ok(options)
}

/// Only `refs/wip/<name>` (non-empty name) is replayable; every other namespace has other owners.
fn validate_ref(git: &Git<'_>, reference: &str) -> Result<(), String> {
    match reference.strip_prefix("refs/wip/") {
        Some(rest) if !rest.is_empty() => {}
        _ => {
            return Err(format!(
                "wip-replay ref must be under refs/wip/: {reference}"
            ))
        }
    }
    git.run(&["check-ref-format", reference], &[])
        .map_err(|_| format!("wip-replay ref is not a valid ref name: {reference}"))?;
    let (code, _, _) = git.run_raw(&["symbolic-ref", "--quiet", reference], &[])?;
    if code == Some(0) {
        return Err(format!("wip-replay ref must not be symbolic: {reference}"));
    }
    Ok(())
}

#[derive(Debug)]
struct Delta {
    status: char,
    new_mode: String,
    new_oid: String,
    path: String,
}

/// Parse `diff-tree -r --no-renames --raw -z` output.
fn parse_delta(bytes: &[u8]) -> Result<Vec<Delta>, String> {
    let fields = split_nul(bytes);
    let mut deltas = Vec::new();
    for pair in fields.chunks(2) {
        let [meta, path] = pair else {
            return Err("malformed diff-tree output".into());
        };
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if parts.len() != 5 {
            return Err(format!("malformed diff-tree record: {meta}"));
        }
        deltas.push(Delta {
            status: parts[4].chars().next().unwrap_or('?'),
            new_mode: parts[1].to_string(),
            new_oid: parts[3].to_string(),
            path: path.clone(),
        });
    }
    Ok(deltas)
}

/// What a path looked like on disk before we touched it (for undo).
enum Saved {
    Absent,
    File { bytes: Vec<u8>, mode: u32 },
    Link(PathBuf),
}

fn save(path: &Path) -> Result<Saved, String> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Saved::Absent),
        Err(error) => Err(format!("stat {}: {error}", path.display())),
        Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(path)
            .map(Saved::Link)
            .map_err(|error| format!("readlink {}: {error}", path.display())),
        Ok(meta) if meta.is_file() => Ok(Saved::File {
            bytes: std::fs::read(path)
                .map_err(|error| format!("read {}: {error}", path.display()))?,
            mode: file_mode(&meta),
        }),
        Ok(_) => Err(format!(
            "{} is not a regular file or symlink",
            path.display()
        )),
    }
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn restore(path: &Path, saved: &Saved) -> std::io::Result<()> {
    remove_entry(path)?;
    match saved {
        Saved::Absent => Ok(()),
        Saved::File { bytes, mode } => {
            std::fs::write(path, bytes)?;
            apply_mode(path, *mode)
        }
        Saved::Link(target) => create_symlink(target, path),
    }
}

/// Refuse any write whose parent chain is not plain directories on disk.
fn check_parents(top: &Path, relative: &str) -> Result<(), String> {
    let mut current = top.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("stat {}: {error}", current.display())),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "parent {} of {relative} is not a plain directory",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

struct Plan {
    deltas: Vec<Delta>,
    blobs: Vec<Option<Vec<u8>>>,
}

/// Apply the delta; on failure restore every touched path (reverse order) and the created dirs.
fn apply(top: &Path, plan: &Plan) -> Result<(), String> {
    let mut undo: Vec<(PathBuf, Saved)> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let result = (|| -> Result<(), String> {
        for (delta, blob) in plan.deltas.iter().zip(&plan.blobs) {
            let path = top.join(&delta.path);
            undo.push((path.clone(), save(&path)?));
            remove_entry(&path).map_err(|error| format!("remove {}: {error}", delta.path))?;
            let Some(bytes) = blob else { continue };
            let mut missing = Vec::new();
            let mut ancestor = path.parent();
            while let Some(dir) = ancestor.filter(|dir| *dir != top && !dir.exists()) {
                missing.push(dir.to_path_buf());
                ancestor = dir.parent();
            }
            std::fs::create_dir_all(path.parent().unwrap_or(top))
                .map_err(|error| format!("mkdir for {}: {error}", delta.path))?;
            created_dirs.extend(missing);
            if delta.new_mode == "120000" {
                let target = String::from_utf8_lossy(bytes).into_owned();
                create_symlink(Path::new(&target), &path)
                    .map_err(|error| format!("symlink {}: {error}", delta.path))?;
            } else {
                std::fs::write(&path, bytes)
                    .map_err(|error| format!("write {}: {error}", delta.path))?;
                let mode = if delta.new_mode == "100755" {
                    0o755
                } else {
                    0o644
                };
                apply_mode(&path, mode)
                    .map_err(|error| format!("chmod {}: {error}", delta.path))?;
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut rollback_failures = Vec::new();
        for (path, saved) in undo.iter().rev() {
            if let Err(rollback) = restore(path, saved) {
                rollback_failures.push(format!("{}: {rollback}", path.display()));
            }
        }
        for dir in created_dirs.iter() {
            let _ = std::fs::remove_dir(dir);
        }
        return Err(if rollback_failures.is_empty() {
            format!("{error}; rolled back")
        } else {
            format!(
                "{error}; rollback incomplete: {}",
                rollback_failures.join("; ")
            )
        });
    }
    Ok(())
}

/// Replay `options.reference`; returns the JSON report and whether the replay succeeded
/// (a conflict or blocked path is a reported, zero-change failure).
pub fn replay(options: &WipReplayOptions) -> Result<(Value, bool), String> {
    let checkout = match &options.checkout {
        Some(path) => path.clone(),
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let probe = Git {
        top: &checkout,
        index: None,
    };
    let top = PathBuf::from(probe.text(&["rev-parse", "--show-toplevel"])?);
    let git = Git {
        top: &top,
        index: None,
    };
    validate_ref(&git, &options.reference)?;
    let snapshot = git
        .text(&[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", options.reference),
        ])
        .map_err(|_| format!("ref {} does not name a commit", options.reference))?;
    let parents = git.text(&["rev-list", "--parents", "-n", "1", &snapshot])?;
    let parents: Vec<&str> = parents.split(' ').skip(1).collect();
    let [base] = parents[..] else {
        return Err(format!(
            "{snapshot} is not a wip-snapshot commit (needs exactly one parent)"
        ));
    };
    let head = git.text(&["rev-parse", "--verify", "HEAD^{commit}"])?;

    // Current working state W as an unreferenced commit (objects only).
    let scratch = ScratchIndex::create()?;
    let scratch_git = Git {
        top: &top,
        index: Some(scratch.index_file()),
    };
    scratch_git.run(&["read-tree", &head], &[])?;
    scratch_git.run(&["add", "-A"], &[])?;
    let work_tree = scratch_git.text(&["write-tree"])?;
    let identity: Vec<(&str, &str)> = COMMIT_IDENTITY.to_vec();
    let work_commit = String::from_utf8_lossy(&git.run(
        &[
            "commit-tree",
            &work_tree,
            "-p",
            &head,
            "-m",
            "wip-replay working state",
        ],
        &identity,
    )?)
    .trim()
    .to_string();

    let merge_base = format!("--merge-base={base}");
    let (code, stdout, stderr) = git.run_raw(
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--no-messages",
            &merge_base,
            &work_commit,
            &snapshot,
        ],
        &[],
    )?;
    let fields = split_nul(&stdout);
    let mut report = json!({
        "ref": options.reference,
        "checkout": top.to_string_lossy(),
        "snapshot_commit": snapshot,
        "base_commit": base,
        "head": head,
        "dry_run": options.dry_run,
    });
    match code {
        Some(0) => {}
        Some(1) => {
            let conflicts: BTreeSet<&String> = fields.iter().skip(1).collect();
            report["status"] = json!("conflict");
            report["conflicts"] = json!(conflicts);
            return Ok((report, false));
        }
        _ => return Err(format!("git merge-tree failed: {stderr}")),
    }
    let result_tree = fields
        .first()
        .ok_or("git merge-tree returned no tree")?
        .clone();

    let raw = git.run(
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--raw",
            "-z",
            &work_tree,
            &result_tree,
        ],
        &[],
    )?;
    let deltas = parse_delta(&raw)?;
    let paths: Vec<Value> = deltas
        .iter()
        .map(|delta| json!({"status": delta.status.to_string(), "path": delta.path}))
        .collect();
    report["paths"] = json!(paths);
    if deltas.is_empty() {
        report["status"] = json!("already_applied");
        return Ok((report, true));
    }

    // Preflight: nothing is written until every path is known to be safe and readable.
    let mut blocked = Vec::new();
    let mut blobs = Vec::with_capacity(deltas.len());
    for delta in &deltas {
        let on_disk = top.join(&delta.path);
        if delta.new_mode == "160000" {
            blocked.push(format!(
                "{}: submodule entries are not replayable",
                delta.path
            ));
        }
        if delta.status == 'A' && std::fs::symlink_metadata(&on_disk).is_ok() {
            blocked.push(format!(
                "{}: exists on disk but is not part of the working state (ignored file?)",
                delta.path
            ));
        }
        if delta.status != 'D' {
            if let Err(reason) = check_parents(&top, &delta.path) {
                blocked.push(reason);
            }
            blobs.push(Some(git.run(&["cat-file", "blob", &delta.new_oid], &[])?));
        } else {
            blobs.push(None);
        }
    }
    if !blocked.is_empty() {
        report["status"] = json!("blocked");
        report["blocked"] = json!(blocked);
        return Ok((report, false));
    }
    if options.dry_run {
        report["status"] = json!("would_apply");
        return Ok((report, true));
    }
    apply(&top, &Plan { deltas, blobs })?;
    report["status"] = json!("replayed");
    Ok((report, true))
}
