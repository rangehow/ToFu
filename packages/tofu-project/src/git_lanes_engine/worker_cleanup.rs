//! Targeted worker retirement. The worker root can contain lanes belonging to
//! multiple repositories, so it is never a source of recyclable spares.

use super::{integration::checkout_paths, lane_err, lanes_git, repo_admin_lock, WIP_REF_PREFIX};
use crate::error::ProjectResult;
use crate::worktree_prune::check_worker_checkout;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// DAG completion only grants removal of the verified tip. Swarm can also
/// retain a branch, or explicitly discard work in its recorded checkout.
pub enum WorkerCleanup<'a> {
    VerifiedDag {
        checkpoint: &'a str,
    },
    Swarm {
        workspace: &'a Path,
        delete_branch: bool,
        force: bool,
    },
}

fn read_worker_head(admin: &Path) -> ProjectResult<String> {
    let head_bytes = crate::fs_compat::read_regular_nofollow_bounded(
        &admin.join("HEAD"),
        crate::worktree_prune::MAX_GIT_POINTER_BYTES,
    )?;
    String::from_utf8(head_bytes).map_err(|_| lane_err("Invalid worker HEAD"))
}

pub fn reclaim_worker_lane(
    project: &Path,
    owner_root: &Path,
    branch: &str,
    request: WorkerCleanup<'_>,
) -> ProjectResult<bool> {
    let (workspace, checkpoint, delete_branch, force) = match request {
        WorkerCleanup::VerifiedDag { checkpoint }
            if branch.starts_with("dag/") || branch.starts_with("tofu-dag-r") =>
        {
            (None, Some(checkpoint), true, false)
        }
        WorkerCleanup::Swarm {
            workspace,
            delete_branch,
            force,
        } if branch.starts_with("swarm/") => (Some(workspace), None, delete_branch, force),
        _ => return Err(lane_err("Refusing to clean a non-worker branch")),
    };
    super::require_worker_root(owner_root)?;
    let root = fs::canonicalize(owner_root)?;
    let (project, common, admin) = checkout_paths(project)?;
    let git = |args: &[&str]| lanes_git(&project, args, &HashMap::new(), &[], "", None, true);
    let branch_ref = format!("refs/heads/{branch}");
    let saved = format!("{WIP_REF_PREFIX}{branch}");
    let head = read_worker_head(&admin)?;
    let trunk = head
        .trim_end()
        .strip_prefix("ref: refs/heads/")
        .map(|name| format!("refs/heads/{name}"))
        .ok_or_else(|| lane_err("Refusing worker cleanup from a detached project"))?;
    if trunk == branch_ref {
        return Err(lane_err("Refusing to remove the project branch"));
    }
    // Asking Git for worktreepath walks every registration. Swarm already
    // knows the exact path. DAG stores only the branch, so request the path
    // in the same query as the tip, target and saved-work check.
    let format = if workspace.is_some() {
        "--format=%(refname)%00%(objectname)%00%(symref)%00%00"
    } else {
        "--format=%(refname)%00%(objectname)%00%(symref)%00%(worktreepath)%00"
    };
    // Ordinary Swarm retirement has an explicit path and keeps Git's dirty
    // check. Probe other processes when discovering a path by branch alone
    // or when the caller explicitly disables that check.
    let cwds = if workspace.is_none() || force {
        crate::worktree_prune::live_process_cwds().map_err(lane_err)?
    } else {
        Vec::new()
    };
    let lock = repo_admin_lock(&project);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let refs = git(&["for-each-ref", format, "--", &branch_ref, &trunk, &saved])?;
    let raw = std::str::from_utf8(&refs.stdout).map_err(|_| lane_err("Invalid worker ref data"))?;
    let mut target = None;
    let mut worker = None;
    for record in raw.split_terminator("\0\n") {
        let mut fields = record.split('\0');
        let (Some(name), Some(oid), Some(""), Some(path), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(lane_err("Unexpected or symbolic worker ref"));
        };
        if name == saved {
            return Err(lane_err(format!(
                "Worker {branch} has saved work at {saved}"
            )));
        }
        if name == branch_ref {
            worker = Some((oid, path));
        } else if name == trunk {
            target = Some(oid);
        }
    }
    let Some((tip, path)) = worker else {
        return Ok(false);
    };
    let Some(target) = target else {
        return Err(lane_err("Missing project branch"));
    };
    if checkpoint.is_some_and(|expected| expected != tip) {
        return Err(lane_err(
            "Worker branch advanced past the verified checkpoint",
        ));
    }
    if delete_branch && !force && tip != target {
        git(&["merge-base", "--is-ancestor", tip, target])?;
    }
    let workspace = workspace.unwrap_or_else(|| Path::new(path));
    let path = check_worker_checkout(workspace, &root, &project, &common, &branch_ref, &cwds)
        .map_err(|reason| lane_err(format!("Refusing worker cleanup for {branch}: {reason}")))?;
    let path = path
        .to_str()
        .ok_or_else(|| lane_err("Invalid worker checkout path"))?;
    // Git's non-forced remove performs a final status check including
    // untracked files. A refusal must never fall through to filesystem deletion.
    let mut args = vec![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "status.showUntrackedFiles=all",
        "worktree",
        "remove",
    ];
    if force {
        args.push("--force");
    }
    args.extend(["--", path]);
    git(&args)?;
    if delete_branch {
        git(&["branch", if force { "-D" } else { "-d" }, "--", branch])?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::TempDirGuard;
    use super::*;

    fn git(repo: &Path, args: &[&str]) -> String {
        lanes_git(repo, args, &HashMap::new(), &[], "", None, true)
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned()
    }

    fn create(repo: &Path, workspace: &Path, branch: &str) -> String {
        fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-b", "main"]);
        git(repo, &["config", "user.name", "Worker Cleanup"]);
        git(repo, &["config", "user.email", "test@example.org"]);
        git(repo, &["commit", "--allow-empty", "-m", "initial"]);
        git(
            repo,
            &["worktree", "add", "-b", branch, workspace.to_str().unwrap()],
        );
        git(repo, &["rev-parse", "HEAD"])
    }

    #[test]
    fn worker_registration_preserves_an_unborn_peer_branch() {
        let tmp = TempDirGuard::new("worker-unborn-").unwrap();
        let project = tmp.path().join("project");
        let peer = tmp.path().join("peer");
        let root = tmp.path().join("workers");
        let tip = create(&project, &peer, "peer");
        let linked = tmp.path().join("linked");
        git(
            &project,
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );
        let branch = "swarm/run/agent";
        let reference = format!("refs/heads/{branch}");
        git(&peer, &["symbolic-ref", "HEAD", &reference]);
        fs::write(peer.join("keep"), "peer data").unwrap();
        let inventory = || git(&project, &["worktree", "list", "--porcelain", "-z"]);
        let before = inventory();
        assert!(git(&project, &["branch", "--list", branch]).is_empty());
        for (source, base) in [
            (&project, None),
            (&project, Some(tip.as_str())),
            (&linked, None),
        ] {
            assert!(super::super::create_worker_lane(
                source.to_str().unwrap(),
                branch,
                base,
                root.to_str().unwrap(),
                &HashMap::new(),
            )
            .is_err());
            assert!(git(&project, &["branch", "--list", branch]).is_empty());
            assert_eq!(inventory(), before);
            assert_eq!(fs::read(peer.join("keep")).unwrap(), b"peer data");
        }
    }

    #[test]
    fn worker_registration_avoids_missing_registered_path() {
        let tmp = TempDirGuard::new("worker-registration-").unwrap();
        let project = tmp.path().join("project");
        let root = tmp.path().join("workers");
        let branch = "swarm/run/agent";
        let old = root.join("swarm-run-agent");
        let parked = tmp.path().join("parked");
        let tip = create(&project, &old, "peer");
        // A checkout moved outside Git still has a live administrative record.
        fs::write(old.join("keep"), "peer data").unwrap();
        fs::rename(&old, &parked).unwrap();
        let inventory = || git(&project, &["worktree", "list", "--porcelain"]);
        let before = inventory();
        let worker = super::super::create_worker_lane(
            project.to_str().unwrap(),
            branch,
            None,
            root.to_str().unwrap(),
            &HashMap::new(),
        )
        .unwrap();
        let workspace = Path::new(worker["path"].as_str().unwrap());
        assert!(!old.exists());
        assert_eq!(git(workspace, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(workspace, &["branch", "--show-current"]), branch);
        assert!(reclaim_worker_lane(
            &project,
            &root,
            branch,
            WorkerCleanup::Swarm {
                workspace,
                delete_branch: true,
                force: false
            }
        )
        .unwrap());
        assert_eq!(inventory(), before);
        assert_eq!(fs::read(parked.join("keep")).unwrap(), b"peer data");
        assert!(git(&project, &["branch", "--list", branch]).is_empty());
    }

    #[test]
    fn verified_dag_cleanup_requires_exact_tip_and_preserves_saved_or_locked_work() {
        let tmp = TempDirGuard::new("dag-cleanup-").unwrap();
        let project = tmp.path().join("repo");
        let root = tmp.path().join("7");
        let ws = root.join("worker with spaces");
        let branch = crate::write_lease_arbiter::dag_lane_branch(4, "node/one");
        let tip = create(&project, &ws, &branch);
        let remove = |checkpoint: &str| {
            reclaim_worker_lane(
                &project,
                &root,
                &branch,
                WorkerCleanup::VerifiedDag { checkpoint },
            )
        };
        assert!(remove("obsolete").is_err());
        let saved = format!("{WIP_REF_PREFIX}{branch}");
        git(&project, &["update-ref", &saved, &tip]);
        assert!(remove(&tip).is_err());
        git(&project, &["update-ref", "-d", &saved]);
        git(&project, &["worktree", "lock", ws.to_str().unwrap()]);
        assert!(remove(&tip).is_err());
        git(&project, &["worktree", "unlock", ws.to_str().unwrap()]);
        git(&project, &["config", "status.showUntrackedFiles", "no"]);
        fs::write(ws.join("keep"), "untracked").unwrap();
        assert!(remove(&tip).is_err());
        assert_eq!(fs::read(ws.join("keep")).unwrap(), b"untracked");
        fs::remove_file(ws.join("keep")).unwrap();
        git(&ws, &["commit", "--allow-empty", "-m", "new work"]);
        let next = git(&ws, &["rev-parse", "HEAD"]);
        assert!(remove(&next).is_err(), "unmerged tip");
        git(&project, &["merge", "--ff-only", &branch]);
        assert!(remove(&tip).is_err(), "branch advanced after verification");
        assert!(ws.is_dir());
        assert!(remove(&next).unwrap());
        assert!(!ws.exists());
        assert!(!remove(&next).unwrap());
    }

    #[test]
    fn forced_cleanup_never_crosses_repo_or_owner_or_follows_fake_registration() {
        let tmp = TempDirGuard::new("swarm-cleanup-").unwrap();
        let project = tmp.path().join("project");
        let root = tmp.path().join("workers");
        let a = root.join("a");
        let b = root.join("b");
        let branch = "swarm/run/agent";
        create(&project, &a, branch);
        create(&tmp.path().join("other"), &b, branch);
        let remove = |owner: &Path, workspace: &Path| {
            reclaim_worker_lane(
                &project,
                owner,
                branch,
                WorkerCleanup::Swarm {
                    workspace,
                    delete_branch: true,
                    force: true,
                },
            )
        };
        assert!(remove(&root, &b).is_err());
        assert!(remove(&root, &root).is_err());
        assert!(remove(tmp.path(), &a).is_err());
        let fake = root.join("fake");
        fs::create_dir(&fake).unwrap();
        fs::copy(a.join(".git"), fake.join(".git")).unwrap();
        assert!(remove(&root, &fake).is_err());
        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&a, &alias).unwrap();
            assert!(remove(&root, &alias).is_err());
        }
        let admin = git(&a, &["rev-parse", "--absolute-git-dir"]);
        for marker in [
            "index.lock",
            "MERGE_HEAD",
            "rebase-merge",
            "rebase-apply",
            "locked",
        ] {
            let path = Path::new(&admin).join(marker);
            fs::write(&path, "").unwrap();
            assert!(remove(&root, &a).is_err());
            fs::remove_file(path).unwrap();
        }
        assert!(a.is_dir() && b.is_dir() && fake.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn worker_head_reader_rejects_symlink_fifo_and_oversized_head() {
        use crate::fs_compat::make_fifo;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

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

        let tmp = TempDirGuard::new("worker-head-nofollow-").unwrap();
        let admin = tmp.path().join("admin");
        fs::create_dir(&admin).unwrap();
        let head_path = admin.join("HEAD");
        fs::write(&head_path, "ref: refs/heads/main\n").unwrap();
        assert_eq!(read_worker_head(&admin).unwrap(), "ref: refs/heads/main\n");

        let saved_head = tmp.path().join("saved-HEAD");
        fs::rename(&head_path, &saved_head).unwrap();
        symlink(&saved_head, &head_path).unwrap();
        let err = read_worker_head(&admin).expect_err("symlinked worker HEAD must be rejected");
        assert!(matches!(err, crate::error::ProjectError::Os(_)), "{err:?}");
        fs::remove_file(&head_path).unwrap();

        make_fifo(&head_path);
        let admin_for_fifo = admin.clone();
        let fifo_path = head_path.clone();
        let result = run_without_blocking("worker HEAD FIFO", &fifo_path, move || {
            read_worker_head(&admin_for_fifo).map_err(|err| format!("{err:?}"))
        });
        assert!(
            result.as_ref().is_err_and(|err| err.contains("Os(")),
            "{result:?}"
        );
        fs::remove_file(&head_path).unwrap();

        let file = fs::File::create(&head_path).unwrap();
        file.set_len(crate::worktree_prune::MAX_GIT_POINTER_BYTES + 1)
            .unwrap();
        drop(file);
        let err = read_worker_head(&admin).expect_err("oversized worker HEAD must be rejected");
        assert!(matches!(err, crate::error::ProjectError::Os(_)), "{err:?}");
    }
}
