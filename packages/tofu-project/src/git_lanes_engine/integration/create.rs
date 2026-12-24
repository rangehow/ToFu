//! Durable intent for creating a managed integration checkout.

use super::checkpoint::{checked_oid, direct_revision, revision, AdmissionLease};
use super::{integration_writer, lane_err, lanes_git, linear_checkpoint, project_identity};
use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine::lanes_capture_working_tree;
use crate::landing_ops_core::mq_atomic_write;
use fs2::FileExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

pub struct ManagedWriter {
    _admission: AdmissionLease,
    intent: PathBuf,
    input_ref: Option<String>,
    pub project: PathBuf,
    pub checkout: PathBuf,
    pub base: String,
}

pub fn create_integration_writer(
    project: &Path,
    managed_root: &Path,
    owner: i64,
    safe_work: &str,
) -> ProjectResult<ManagedWriter> {
    create_writer(project, managed_root, owner, safe_work, false)
}

/// Start a file assignment from the canonical project input frozen at creation.
pub fn create_assignment_writer(
    project: &Path,
    managed_root: &Path,
    owner: i64,
    safe_work: &str,
) -> ProjectResult<ManagedWriter> {
    create_writer(project, managed_root, owner, safe_work, true)
}

fn create_writer(
    project: &Path,
    managed_root: &Path,
    owner: i64,
    safe_work: &str,
    assignment: bool,
) -> ProjectResult<ManagedWriter> {
    if owner <= 0
        || safe_work.is_empty()
        || !safe_work
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        || matches!(safe_work, "." | "..")
    {
        return Err(lane_err("Invalid integration writer identity"));
    }
    let env = HashMap::new();
    let (project, common) = project_identity(project)?;
    fs::create_dir_all(managed_root)
        .map_err(|error| lane_err(format!("Cannot open managed workspace root: {error}")))?;
    let managed_root = fs::canonicalize(managed_root)
        .map_err(|error| lane_err(format!("Cannot resolve managed workspace root: {error}")))?;
    let project_key = format!("{:x}", Sha256::digest(project.to_string_lossy().as_bytes()));
    let parent = managed_root
        .join(&project_key[..12])
        .join(format!("u{owner}"));
    fs::create_dir_all(&parent)
        .map_err(|error| lane_err(format!("Cannot prepare managed workspace parent: {error}")))?;
    if fs::canonicalize(&parent).ok().as_ref() != Some(&parent) {
        return Err(lane_err(
            "Managed workspace parent moved outside its registered directory",
        ));
    }
    let checkout = parent.join(safe_work);
    let checkout_path = checkout
        .to_str()
        .ok_or_else(|| lane_err("Managed workspace path is not UTF-8"))?;
    let metadata = common.join("tofu-integration");
    fs::create_dir_all(&metadata).map_err(|error| {
        lane_err(format!(
            "Cannot prepare integration intent directory: {error}"
        ))
    })?;
    let key = format!("{:x}", Sha256::digest(checkout_path.as_bytes()));
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(metadata.join(format!("{key}.lock")))
        .map_err(|error| lane_err(format!("Cannot open integration writer lease: {error}")))?;
    lock.try_lock_exclusive().map_err(|error| {
        ProjectError::workspace_busy(format!("Integration writer lease unavailable: {error}"))
    })?;
    let lock = AdmissionLease::from_locked(lock);
    let intent = metadata.join(format!("{key}.create.json"));
    let input_ref = assignment.then(|| format!("refs/tofu/assignment-input/{key}"));
    let git = |args: &[&str], check| lanes_git(&project, args, &env, &[], "", None, check);
    let revision = |name: &str| -> ProjectResult<Option<String>> {
        let reply = git(&["rev-parse", "--verify", "--quiet", name], false)?;
        match reply.code {
            0 => Ok(Some(reply.stdout_str().trim().to_owned())),
            1 if reply.stderr.is_empty() => Ok(None),
            _ => Err(lane_err("Cannot read integration revision")),
        }
    };
    let frozen = match crate::fs_compat::read_regular_nofollow_bounded(
        &intent,
        tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES as u64,
    ) {
        Ok(data) => serde_json::from_slice::<Value>(&data)
            .map_err(|_| lane_err("Invalid managed writer intent"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if checkout.symlink_metadata().is_ok() {
                return Err(ProjectError::workspace_busy(
                    "Managed checkout already exists without its creation intent",
                ));
            }
            let base = if let Some(reference) = input_ref.as_deref() {
                match direct_revision(&project, reference)? {
                    Some(recovered) => recovered,
                    None => {
                        let base = assignment_input(&project, &env)?;
                        git(
                            &[
                                "update-ref",
                                "--no-deref",
                                reference,
                                &base,
                                &"0".repeat(base.len()),
                            ],
                            true,
                        )?;
                        base
                    }
                }
            } else {
                let head =
                    revision("HEAD")?.ok_or_else(|| lane_err("The project has no commits"))?;
                let candidate = revision("refs/tofu/candidate")?.unwrap_or_else(|| head.clone());
                if git(&["merge-base", &head, &candidate], false)?.code != 0 {
                    return Err(ProjectError::workspace_busy(
                        "The integration candidate belongs to a different history",
                    ));
                }
                candidate
            };
            let frozen = json!({"owner":owner,"project":project,"checkout":checkout,"work":safe_work,"base":base,"assignment":assignment});
            let file = intent
                .to_str()
                .ok_or_else(|| lane_err("Integration intent path is not UTF-8"))?;
            mq_atomic_write(file, &frozen)?;
            frozen
        }
        Err(error) => {
            return Err(lane_err(format!(
                "Cannot read managed writer intent: {error}"
            )))
        }
    };
    let base = frozen["base"]
        .as_str()
        .filter(|oid| {
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or_else(|| lane_err("Invalid integration starting commit"))?;
    if frozen["owner"] != owner
        || frozen["project"] != json!(project)
        || frozen["checkout"] != json!(checkout)
        || frozen["work"] != safe_work
        || frozen["assignment"].as_bool().unwrap_or(false) != assignment
    {
        return Err(lane_err("Managed writer intent changed its binding"));
    }
    if !checkout.exists() {
        git(
            &["worktree", "add", "--detach", "--", checkout_path, base],
            true,
        )?;
    }
    let writer = integration_writer(&project, &checkout)?;
    if writer.checkout != checkout {
        return Err(lane_err("Managed writer checkout changed its path"));
    }
    Ok(ManagedWriter {
        _admission: lock,
        intent,
        input_ref,
        project,
        checkout,
        base: base.to_owned(),
    })
}

fn assignment_input(project: &Path, env: &HashMap<String, String>) -> ProjectResult<String> {
    if linear_checkpoint(project, env)? {
        return revision(project, "HEAD")?.ok_or_else(|| lane_err("The project has no commits"));
    }
    let path = project
        .to_str()
        .ok_or_else(|| lane_err("Project path is not UTF-8"))?;
    let observed = lanes_capture_working_tree(path, env)?;
    let head = checked_oid(observed["head"].as_str().unwrap_or_default())?;
    let tree = checked_oid(observed["tree"].as_str().unwrap_or_default())?;
    let head_tree = revision(project, &format!("{head}^{{tree}}"))?;
    if head_tree.as_deref() == Some(tree) {
        return Ok(head.to_owned());
    }
    let source = lanes_git(
        project,
        &[
            "commit-tree",
            tree,
            "-p",
            head,
            "-m",
            "Capture assignment input",
        ],
        env,
        &[
            ("GIT_AUTHOR_NAME", "Tofu Workspace"),
            ("GIT_AUTHOR_EMAIL", "workspace@tofu.local"),
            ("GIT_COMMITTER_NAME", "Tofu Workspace"),
            ("GIT_COMMITTER_EMAIL", "workspace@tofu.local"),
        ],
        "",
        None,
        true,
    )?;
    Ok(checked_oid(source.stdout_str().trim())?.to_owned())
}

impl ManagedWriter {
    /// A confirmed registration replaces the creation intent as the authority.
    pub fn confirm(self) -> ProjectResult<()> {
        if let Some(reference) = &self.input_ref {
            if let Some(pinned) = direct_revision(&self.project, reference)? {
                if pinned != self.base {
                    return Err(lane_err("Assignment input pin changed before registration"));
                }
                let _ = lanes_git(
                    &self.project,
                    &["update-ref", "--no-deref", "-d", reference, &self.base],
                    &HashMap::new(),
                    &[],
                    "",
                    None,
                    true,
                )?;
            }
        }
        fs::remove_file(&self.intent)
            .map_err(|error| lane_err(format!("Cannot retire managed writer intent: {error}")))?;
        let parent = self.intent.parent().expect("integration intent has parent");
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|error| lane_err(format!("Cannot sync integration writer directory: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_lanes_engine::TempDirGuard;

    #[test]
    fn assignment_input_recovers_the_original_snapshot_and_its_pin() {
        let scratch = TempDirGuard::new("assignment-input-").unwrap();
        let project = scratch.path().join("project");
        let workspaces = scratch.path().join("workspaces");
        fs::create_dir(&project).unwrap();
        let git = |args: &[&str]| {
            lanes_git(&project, args, &HashMap::new(), &[], "", None, true)
                .unwrap()
                .stdout_str()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "--local", "user.name", "Fixture"]);
        git(&["config", "--local", "user.email", "fixture@example.test"]);
        git(&["config", "--local", "tofu.linearCheckpoint", "false"]);
        fs::write(project.join("file.txt"), "base\n").unwrap();
        git(&["add", "--", "file.txt"]);
        git(&["commit", "-m", "Base"]);
        let head = git(&["rev-parse", "HEAD"]);
        let index = fs::read(project.join(".git/index")).unwrap();
        fs::write(project.join("file.txt"), "observed input\n").unwrap();
        let first = create_assignment_writer(&project, &workspaces, 1, "file-worker").unwrap();
        let base = first.base.clone();
        assert_ne!(base, head.trim());
        drop(first);
        fs::write(project.join("file.txt"), "later owner edit\n").unwrap();
        let writer = create_assignment_writer(&project, &workspaces, 1, "file-worker").unwrap();
        assert_eq!(writer.base, base);
        assert_eq!(
            fs::read_to_string(writer.checkout.join("file.txt")).unwrap(),
            "observed input\n"
        );
        writer.confirm().unwrap();
        assert_eq!(git(&["for-each-ref", "refs/tofu/assignment-input"]), "");
        assert_eq!(fs::read(project.join(".git/index")).unwrap(), index);
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
    }

    #[cfg(unix)]
    #[test]
    fn intent_reader_rejects_symlink_fifo_and_oversize_without_blocking() {
        use crate::fs_compat::make_fifo;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;
        use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

        fn run_without_blocking<T: Send + 'static>(
            label: &str,
            fifo: &Path,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(f());
            });
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(value) => value,
                Err(_) => {
                    let _ = fs::OpenOptions::new().write(true).open(fifo);
                    panic!("{label} blocked on FIFO {}", fifo.display());
                }
            }
        }

        let scratch = TempDirGuard::new("intent-nofollow-").unwrap();
        let project = scratch.path().join("project");
        let workspaces = scratch.path().join("workspaces");
        fs::create_dir(&project).unwrap();
        let git = |args: &[&str]| {
            lanes_git(&project, args, &HashMap::new(), &[], "", None, true)
                .unwrap()
                .stdout_str()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "--local", "user.name", "Fixture"]);
        git(&["config", "--local", "user.email", "fixture@example.test"]);
        git(&["config", "--local", "tofu.linearCheckpoint", "false"]);
        fs::write(project.join("file.txt"), "base\n").unwrap();
        git(&["add", "--", "file.txt"]);
        git(&["commit", "-m", "Base"]);
        let head = git(&["rev-parse", "HEAD"]).trim().to_owned();
        let project_canon = fs::canonicalize(&project).unwrap();
        let common = fs::canonicalize(project.join(".git")).unwrap();
        fs::create_dir_all(&workspaces).unwrap();
        let managed_canon = fs::canonicalize(&workspaces).unwrap();
        let project_key = format!(
            "{:x}",
            Sha256::digest(project_canon.to_string_lossy().as_bytes())
        );
        let checkout = managed_canon
            .join(&project_key[..12])
            .join("u1")
            .join("file-worker");
        let key = format!(
            "{:x}",
            Sha256::digest(checkout.to_str().unwrap().as_bytes())
        );
        let metadata = common.join("tofu-integration");
        fs::create_dir_all(&metadata).unwrap();
        let intent = metadata.join(format!("{key}.create.json"));
        let frozen = serde_json::json!({
            "owner": 1,
            "project": project_canon,
            "checkout": checkout,
            "work": "file-worker",
            "base": head,
            "assignment": false
        });

        let target = scratch.path().join("intent-target.json");
        fs::write(&target, serde_json::to_vec(&frozen).unwrap()).unwrap();
        symlink(&target, &intent).unwrap();
        let err = create_integration_writer(&project, &workspaces, 1, "file-worker")
            .map(|_| ())
            .expect_err("symlinked intent must be rejected");
        assert!(
            format!("{err:?}").contains("Cannot read managed writer intent"),
            "{err:?}"
        );
        fs::remove_file(&intent).unwrap();

        make_fifo(&intent);
        let project_fifo = project.clone();
        let workspaces_fifo = workspaces.clone();
        let fifo_path = intent.clone();
        let result = run_without_blocking("integration intent FIFO", &fifo_path, move || {
            create_integration_writer(&project_fifo, &workspaces_fifo, 1, "file-worker")
                .map(|_| ())
                .map_err(|err| format!("{err:?}"))
        });
        assert!(
            result
                .as_ref()
                .is_err_and(|err| err.contains("Cannot read managed writer intent")),
            "{result:?}"
        );
        fs::remove_file(&intent).unwrap();

        let file = File::create(&intent).unwrap();
        file.set_len(MAX_FRAME_BODY_BYTES as u64 + 1).unwrap();
        drop(file);
        let err = create_integration_writer(&project, &workspaces, 1, "file-worker")
            .map(|_| ())
            .expect_err("oversized intent must be rejected");
        assert!(
            format!("{err:?}").contains("exceeds maximum size"),
            "{err:?}"
        );
    }
}
