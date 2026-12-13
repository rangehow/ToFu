//! Record managed folder inputs on their branch without writing checkout files.
//! The landing journal owns index installation, branch CAS and crash recovery.

use super::*;
use crate::git_lanes_engine::{capture_managed_input, refresh_managed_exclude};
use crate::managed_repo_core::validate_manifest;
use managed_adoption::{AdminFile, AdminWrite};

pub(super) fn policy_journal_path(index: &Path) -> PathBuf {
    // landing-fix: a321c3ca3 tofu-managed-input-pending
    index.with_file_name("tofu-managed-input-pending.json")
}

pub(super) fn validate_policy_record(record: &PendingLanding) -> ProjectResult<()> {
    if !record.input_snapshot
        || record.head.is_empty()
        || record.managed_admin.is_empty()
        || record.delivery_ref.is_some()
        || !record.steps.is_empty()
    {
        return Err(landing_err("Invalid managed input publication"));
    }
    Ok(())
}

pub(crate) fn record_working_input(
    start: &Path,
    env: &HashMap<String, String>,
    before_publish: impl FnOnce() -> ProjectResult<()>,
) -> ProjectResult<String> {
    let (top, index) = checkout(start, env)?;
    let root = Path::new(&top);
    let snapshot_journal = pending_path(&index);
    let policy_journal = policy_journal_path(&index);
    if managed_adoption::pending(root) {
        return Err(ProjectError::workspace_busy(
            "Managed adoption recovery is pending",
        ));
    }
    if snapshot_journal.exists() || policy_journal.exists() {
        let _lock = IndexLock::acquire(&index)?;
        if snapshot_journal.exists() && policy_journal.exists() {
            return Err(ProjectError::workspace_busy(
                "Two managed input publications need recovery",
            ));
        }
        let journal = if policy_journal.exists() {
            &policy_journal
        } else {
            &snapshot_journal
        };
        if journal.exists() {
            let record: PendingLanding = read_record(journal)?;
            if journal == &policy_journal {
                validate_policy_record(&record)?;
            } else if !record.input_snapshot {
                return Err(ProjectError::workspace_busy(
                    "Another Git publication is pending",
                ));
            }
            before_publish()?;
            return finish_snapshot(&top, &index, journal, &record, env);
        }
    }
    let branch = cl_git(root, &["symbolic-ref", "-q", "HEAD"], env, &[], None, true)?
        .stdout_str()
        .trim()
        .to_owned();
    if !branch.starts_with("refs/heads/") {
        return Err(landing_err("Managed folder must have a checked-out branch"));
    }
    if !cl_operations_in_progress(root, env)?.is_empty() {
        return Err(ProjectError::workspace_busy(
            "Project has a Git operation in progress",
        ));
    }
    let config = AdminFile::Config
        .read(&index)?
        .ok_or_else(|| landing_err("Managed repository has no local Git configuration"))?
        .0;
    let exclude = AdminFile::Exclude.read(&index)?.map(|(bytes, _)| bytes);
    let original = AdminFile::Manifest
        .read(&index)?
        .ok_or_else(|| landing_err("Managed repository has no policy manifest"))?
        .0;
    let mut manifest: Value = serde_json::from_slice(&original)
        .map_err(|error| landing_err(format!("Invalid managed repository policy: {error}")))?;
    if !validate_manifest(&manifest) {
        return Err(landing_err("Invalid managed repository policy"));
    }
    let previous = manifest.clone();
    let snapshot = capture_managed_input(&top, env, &mut manifest)?;
    let admin = if manifest == previous {
        Vec::new()
    } else {
        let updated =
            serde_json::to_vec_pretty(&manifest).map_err(|error| landing_err(error.to_string()))?;
        let rules = refresh_managed_exclude(exclude.as_deref().unwrap_or_default(), &manifest);
        vec![
            AdminWrite::new(AdminFile::Config, Some(&config), &config),
            AdminWrite::new(AdminFile::Exclude, exclude.as_deref(), &rules),
            AdminWrite::new(AdminFile::Manifest, Some(&original), &updated),
        ]
    };
    let head = string(&snapshot, "head")?;
    let tree = string(&snapshot, "tree")?;
    let head_tree = cl_git(
        root,
        &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
        env,
        &[],
        None,
        true,
    )?;
    let commit = if head_tree.stdout_str().trim() == tree {
        if admin.is_empty() {
            return Ok(head.into());
        }
        head.to_owned()
    } else {
        cl_git(
            root,
            &[
                "commit-tree",
                tree,
                "-p",
                head,
                "-m",
                "Record managed project input",
            ],
            env,
            &[
                ("GIT_AUTHOR_NAME", "Tofu Integration"),
                ("GIT_AUTHOR_EMAIL", "integration@tofu.local"),
                ("GIT_COMMITTER_NAME", "Tofu Integration"),
                ("GIT_COMMITTER_EMAIL", "integration@tofu.local"),
            ],
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned()
    };
    let diff = cl_git(
        root,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-commit-id",
            head,
            &commit,
        ],
        env,
        &[],
        None,
        true,
    )?;
    let diff = std::str::from_utf8(&diff.stdout)
        .map_err(|_| landing_err("Project input contains a path that is not UTF-8"))?;
    let changes = cl_parse_changes(diff);

    let _lock = IndexLock::acquire(&index)?;
    let current_branch = cl_git(root, &["symbolic-ref", "-q", "HEAD"], env, &[], None, false)?;
    if snapshot_journal.exists()
        || policy_journal.exists()
        || managed_adoption::pending(root)
        || current_branch.stdout_str().trim() != branch
        || cl_rev(root, &branch, env)? != head
        || !cl_operations_in_progress(root, env)?.is_empty()
    {
        return Err(ProjectError::workspace_busy(
            "Project input changed before publication",
        ));
    }
    let before = read_index(&index, true)?;
    let index_bytes = if commit == head {
        before.clone()
    } else if before.is_empty() {
        let scratch = TempDirGuard::new("project-input-index-")?;
        let private = scratch.path().join("index");
        let private_path = private
            .to_str()
            .ok_or_else(|| landing_err("Invalid scratch index path"))?;
        cl_git(
            root,
            &["read-tree", tree],
            env,
            &[("GIT_INDEX_FILE", private_path)],
            None,
            true,
        )?;
        read(&private)?
    } else {
        prepare_index(&top, &index, &changes, head.len(), env)?.unwrap_or_else(|| before.clone())
    };
    let record = PendingLanding {
        branch_ref: branch,
        head: head.into(),
        commit: commit.clone(),
        source: commit,
        index_before: hash(&before),
        index_after: hash(&index_bytes),
        prepared_index: encode_b64(&index_bytes),
        steps: Vec::new(),
        state: LandingState::AbortedBeforeMutation,
        input_snapshot: true,
        managed_admin: admin,
        delivery_ref: None,
        delivery_mode: DeliveryMode::WorkingTree,
    };
    let journal = if record.managed_admin.is_empty() {
        snapshot_journal
    } else {
        policy_journal
    };
    drop(managed_adoption::prepare_admin(
        &index,
        &record.managed_admin,
    )?);
    before_publish()?;
    write_record(&journal, &record)?;
    settle_attempt(
        &top,
        &index,
        &journal,
        &record,
        finish_snapshot(&top, &index, &journal, &record, env),
        env,
    )
}

fn prepare_index(
    top: &str,
    index: &Path,
    changes: &[Value],
    oid_length: usize,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Vec<u8>>> {
    let root = Path::new(top);
    let list = |extra: &[(&str, &str)]| {
        let output = cl_git(
            root,
            &["ls-files", "-s", "-v", "-z"],
            env,
            extra,
            None,
            true,
        )?;
        String::from_utf8(output.stdout)
            .map_err(|_| landing_err("Project index contains a path that is not UTF-8"))
    };
    let actual = list(&[])?;
    let mut updates = changes
        .iter()
        .map(|change| {
            let new = &change[2];
            json!({
                "path":change[0],"old":change[1],"new":new,
                "new_mode":new["mode"],"new_oid":new["oid"],
            })
        })
        .collect::<Vec<_>>();
    let keep: HashSet<String> = cl_check_staged(&actual, &updates).into_iter().collect();
    updates.retain(|entry| !keep.contains(entry["path"].as_str().unwrap_or_default()));
    if updates.is_empty() {
        return Ok(None);
    }
    updates.sort_by_key(|entry| entry["new_mode"].is_string());
    let prepared =
        prepare_landing_index(index, top, &updates, oid_length, std::process::id(), env)?;
    let desired = updates
        .iter()
        .map(|entry| entry["path"].as_str().unwrap_or_default())
        .collect::<HashSet<_>>();
    let untouched = |entry: &&str| {
        entry
            .split_once('\t')
            .is_some_and(|(_, path)| !desired.contains(path))
    };
    let path = prepared
        .0
        .to_str()
        .ok_or_else(|| landing_err("Invalid staged index path"))?;
    let resulting = list(&[("GIT_INDEX_FILE", path)])?;
    if !actual
        .split_terminator('\0')
        .filter(untouched)
        .eq(resulting.split_terminator('\0').filter(untouched))
    {
        return Err(ProjectError::workspace_busy(
            "Project input would replace unrelated staged entries",
        ));
    }
    Ok(Some(read(&prepared.0)?))
}

fn finish_snapshot(
    top: &str,
    index: &Path,
    journal: &Path,
    record: &PendingLanding,
    env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let result = finish(top, index, journal, record, env)?;
    if result["status"] != "landed" || result["commit"] != record.commit {
        return Err(ProjectError::workspace_busy(
            "Project input publication needs recovery",
        ));
    }
    Ok(record.commit.clone())
}
