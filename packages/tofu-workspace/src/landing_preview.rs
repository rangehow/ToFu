//! Advisory landing plan for a checked-out branch with concurrent local edits.
//! Commits merge through Green Spine. Uncommitted text is merged in a private
//! scratch object database, and its contents never appear in the receipt.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path};

use git2::{
    AttrCheckFlags, DiffFile, ErrorCode, FileMode, IndexEntry, IndexTime, Repository,
    RepositoryState, Status,
};
use rustix::fs::{openat, Mode, OFlags};
use serde::Serialize;

use crate::green_spine::{in_memory_merge, MergeTreeResult};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathDisposition {
    Clean,
    CarryForward,
    Overlap,
    Staged,
    Structural,
    UnsupportedContent,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathPreview {
    pub path: String,
    pub disposition: PathDisposition,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LandingPreview {
    pub committed_merge: MergeTreeResult,
    pub operation_in_progress: bool,
    pub index_locked: bool,
    pub no_observed_blockers: bool,
    pub paths: Vec<PathPreview>,
}

pub fn preview_landing(repo_path: &Path, source: &str) -> io::Result<LandingPreview> {
    let repo = Repository::discover(repo_path).map_err(io::Error::other)?;
    let head = repo.head().map_err(io::Error::other)?;
    let workdir = repo
        .workdir()
        .filter(|_| head.is_branch())
        .ok_or_else(|| io::Error::other("landing preview requires a checked-out branch"))?;
    let base = head.peel_to_commit().map_err(io::Error::other)?;
    let committed_merge = in_memory_merge(workdir, &base.id().to_string(), source)?;
    let operation_in_progress = repo.state() != RepositoryState::Clean;
    let index_locked = repo.path().join("index.lock").try_exists()?;
    let mut paths = Vec::new();
    if let Some(tree) = &committed_merge.tree {
        let tree = git2::Oid::from_str(tree).map_err(io::Error::other)?;
        let baseline = base.tree().map_err(io::Error::other)?;
        let candidate = repo.find_tree(tree).map_err(io::Error::other)?;
        let diff = repo
            .diff_tree_to_tree(Some(&baseline), Some(&candidate), None)
            .map_err(io::Error::other)?;
        let root = File::open(workdir)?;
        let mut scratch = None;
        for delta in diff.deltas() {
            let old = delta.old_file();
            let new = delta.new_file();
            let path = new
                .path()
                .or_else(|| old.path())
                .ok_or_else(|| io::Error::other("Git returned a change without a path"))?;
            let path_text = path.to_str().ok_or_else(|| {
                io::Error::other("landing preview requires UTF-8 repository paths")
            })?;
            let disposition = inspect_path(&repo, &root, old, new, path, &mut scratch)?;
            paths.push(PathPreview {
                path: path_text.into(),
                disposition,
            });
        }
    }
    let no_observed_blockers = committed_merge.clean
        && !operation_in_progress
        && !index_locked
        && paths.iter().all(|path| {
            matches!(
                path.disposition,
                PathDisposition::Clean | PathDisposition::CarryForward
            )
        });
    Ok(LandingPreview {
        committed_merge,
        operation_in_progress,
        index_locked,
        no_observed_blockers,
        paths,
    })
}

fn inspect_path(
    repo: &Repository,
    root: &File,
    old: DiffFile<'_>,
    new: DiffFile<'_>,
    path: &Path,
    scratch: &mut Option<(tempfile::TempDir, Repository)>,
) -> io::Result<PathDisposition> {
    use PathDisposition::*;
    let status = match repo.status_file(path) {
        Ok(status) => status,
        Err(error) if error.code() == ErrorCode::NotFound => Status::CURRENT,
        Err(error) if error.code() == ErrorCode::Ambiguous => return Ok(Structural),
        Err(error) => return Err(io::Error::other(error)),
    };
    let staged = Status::INDEX_NEW
        | Status::INDEX_MODIFIED
        | Status::INDEX_DELETED
        | Status::INDEX_RENAMED
        | Status::INDEX_TYPECHANGE
        | Status::CONFLICTED;
    if status.intersects(staged) {
        return Ok(Staged);
    }
    if old.id().is_zero() {
        // A newly added path can be blocked by an ignored file or by a
        // non-directory or symlink anywhere in its parent chain.
        return match open_regular(root, path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Clean),
            _ => Ok(Structural),
        };
    }
    if status == Status::CURRENT {
        return Ok(Clean);
    }
    if status != Status::WT_MODIFIED
        || new.id().is_zero()
        || old.mode() != new.mode()
        || !matches!(old.mode(), FileMode::Blob | FileMode::BlobExecutable)
    {
        return Ok(Structural);
    }
    let mut file = match open_regular(root, path) {
        Ok(file) => file,
        Err(_) => return Ok(Structural),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = file.metadata()?.permissions().mode() & 0o100 != 0;
        if executable != (old.mode() == FileMode::BlobExecutable) {
            return Ok(Structural);
        }
    }
    for attr in ["filter", "working-tree-encoding", "merge"] {
        if repo
            .get_attr(path, attr, AttrCheckFlags::FILE_THEN_INDEX)
            .map_err(io::Error::other)?
            .is_some()
        {
            return Ok(UnsupportedContent);
        }
    }
    let mut local = Vec::new();
    file.read_to_end(&mut local)?;
    let base_blob = repo.find_blob(old.id()).map_err(io::Error::other)?;
    let topic_blob = repo.find_blob(new.id()).map_err(io::Error::other)?;
    if [base_blob.content(), topic_blob.content(), &local]
        .iter()
        .any(|bytes| {
            std::str::from_utf8(bytes).is_err()
                || bytes.contains(&0)
                || bytes.windows(2).any(|line| line == b"\r\n")
        })
    {
        return Ok(UnsupportedContent);
    }

    if scratch.is_none() {
        let directory = tempfile::tempdir()?;
        let private = Repository::init_bare(directory.path()).map_err(io::Error::other)?;
        *scratch = Some((directory, private));
    }
    let private = &scratch.as_ref().expect("initialized scratch repository").1;
    let entry = |bytes: &[u8]| -> io::Result<IndexEntry> {
        Ok(IndexEntry {
            ctime: IndexTime::new(0, 0),
            mtime: IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: old.mode().into(),
            uid: 0,
            gid: 0,
            file_size: 0,
            id: private.blob(bytes).map_err(io::Error::other)?,
            flags: 0,
            flags_extended: 0,
            path: old.path_bytes().unwrap_or_default().to_vec(),
        })
    };
    let base = entry(base_blob.content())?;
    let working = entry(&local)?;
    let topic = entry(topic_blob.content())?;
    let result = private
        .merge_file_from_index(&base, &working, &topic, None)
        .map_err(io::Error::other)?;
    Ok(if result.is_automergeable() {
        CarryForward
    } else {
        Overlap
    })
}

fn open_regular(root: &File, path: &Path) -> io::Result<File> {
    let mut components = path.components().peekable();
    let mut parent = root.try_clone()?;
    while let Some(Component::Normal(name)) = components.next() {
        let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if components.peek().is_some() {
            flags |= OFlags::DIRECTORY;
        }
        parent = File::from(openat(&parent, name, flags, Mode::empty())?);
        if components.peek().is_none() && parent.metadata()?.is_file() {
            return Ok(parent);
        }
    }
    Err(io::Error::other("expected a regular repository file"))
}
