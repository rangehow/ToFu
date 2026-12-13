//! Git preparation and replay for a scoped, approved project assignment.

use super::*;
use crate::git_lanes_engine::linear_checkpoint;

pub struct AssignmentDelta<'a> {
    pub base: &'a str,
    pub checkpoint: &'a str,
    pub delivery_id: &'a str,
    pub workspace: &'a Value,
}

pub(super) fn delivery_ref(
    root: &Path,
    reference: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<String>> {
    if !reference
        .strip_prefix("refs/tofu/worktree-delivery/")
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(landing_err("invalid owned worktree delivery reference"));
    }
    if cl_git(
        root,
        &["symbolic-ref", "--quiet", reference],
        env,
        &[],
        None,
        false,
    )?
    .code
        == 0
    {
        return Err(landing_err("worktree delivery reference is symbolic"));
    }
    let result = cl_git(
        root,
        &["rev-parse", "--verify", "--quiet", reference],
        env,
        &[],
        None,
        false,
    )?;
    match result.code {
        0 => Ok(Some(result.stdout_str().trim().to_owned())),
        1 if result.stderr.is_empty() => Ok(None),
        _ => Err(landing_err("cannot read worktree delivery reference")),
    }
}

/// Apply an approved checkpoint's delta using the ordinary landing journal
/// and path preimages. The Git receipt ties publication to the approved delta.
pub fn deliver_assignment_delta(
    checkout_root: &Path,
    delta: AssignmentDelta<'_>,
    allow_path: impl Fn(&str) -> bool,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let AssignmentDelta {
        base,
        checkpoint,
        delivery_id,
        workspace,
    } = delta;
    let (top, index) = checkout(checkout_root, env)?;
    let root = Path::new(&top);
    let reference = format!("refs/tofu/worktree-delivery/{delivery_id}");
    let validate_oid = |oid: &str| {
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    if !validate_oid(base) || !validate_oid(checkpoint) || base.len() != checkpoint.len() {
        return Err(landing_err("invalid worktree delivery revisions"));
    }
    let record_path = pending_path(&index);
    if record_path.exists()
        || managed_adoption::pending(root)
        || input_snapshot::policy_journal_path(&index).exists()
        || delivery_ref(root, &reference, env)?.is_some()
    {
        let _lock = IndexLock::acquire(&index)?;
        if let Some(receipt) = previous_delivery(
            &top,
            &index,
            &record_path,
            &reference,
            base,
            checkpoint,
            env,
        )? {
            return Ok(receipt);
        }
    }
    let branch = delivery_branch(root, env)?;
    if cl_git(
        root,
        &["merge-base", "--is-ancestor", base, checkpoint],
        env,
        &[],
        None,
        false,
    )?
    .code
        != 0
    {
        return Err(landing_err(
            "checkpoint does not contain its registered delivery base",
        ));
    }
    let approved = cl_git(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            checkpoint,
            "--",
        ],
        env,
        &[],
        None,
        true,
    )?;
    let approved = std::str::from_utf8(&approved.stdout)
        .map_err(|_| landing_err("worktree delivery contains a non-UTF-8 path"))?;
    if approved
        .split_terminator('\0')
        .any(|path| !valid_landing_path(path) || !allow_path(path))
    {
        return Err(landing_err(
            "worktree delivery exceeds the approved file scope",
        ));
    }
    loop {
        let head = cl_rev(root, &branch, env)?;
        let commit_delivery = linear_checkpoint(root, env)?;
        let merge = cl_git(
            root,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                "--merge-base",
                base,
                &head,
                checkpoint,
            ],
            env,
            &[],
            None,
            false,
        )?;
        if merge.code == 1 {
            let stdout = merge.stdout_str();
            let paths = stdout
                .split('\0')
                .skip(1)
                .take_while(|path| !path.is_empty())
                .map(str::to_owned)
                .collect();
            return Ok(refused_json(
                "checkpoint overlaps canonical changes",
                paths,
                "",
            ));
        }
        let output = merge.stdout_str();
        let tree = output.split('\0').next().unwrap_or_default().trim();
        if merge.code != 0 || !validate_oid(tree) {
            return Err(landing_err("Git could not prepare the worktree delivery"));
        }
        let plan = cl_plan_steps_rust(&top, &head, tree, true, &[], &Map::new(), None, env)?;
        if !plan["refusals"].as_array().is_some_and(Vec::is_empty) {
            return Ok(refused_json(
                "local checkout changes overlap the delivery",
                Vec::new(),
                "",
            ));
        }
        let steps = plan["steps"]
            .as_array()
            .ok_or_else(|| landing_err("Git delivery returned no steps"))?;
        for step in steps {
            let path = string(step, "path")?;
            if !valid_landing_path(path) || !allow_path(path) {
                return Err(landing_err(
                    "worktree delivery exceeds the approved file scope",
                ));
            }
        }
        let mode = if !commit_delivery {
            DeliveryMode::WorkingTree
        } else {
            let head_tree = cl_git(
                root,
                &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
                env,
                &[],
                None,
                true,
            )?;
            if head_tree.stdout_str().trim() == tree {
                DeliveryMode::Unchanged
            } else {
                DeliveryMode::Committed
            }
        };
        let message = if mode.is_working_tree() {
            delivery_message(base, checkpoint)
        } else {
            let subjects = cl_git(
                root,
                &[
                    "log",
                    "--no-merges",
                    "--format=%s",
                    checkpoint,
                    "--not",
                    base,
                    &head,
                ],
                env,
                &[],
                None,
                true,
            )?
            .stdout_str();
            let subject = crate::delivery_verify_core::tdd_delivery_commit_message(
                workspace,
                &subjects,
                checkpoint,
                "_projectDispatchAdmission",
            );
            format!("{subject}{}", committed_trailer(base, mode))
        };
        let mut args = vec!["commit-tree", tree, "-p", &head];
        if head != checkpoint {
            args.extend(["-p", checkpoint]);
        }
        args.extend(["-m", &message]);
        let identity = [
            ("GIT_AUTHOR_NAME", "Tofu Workspace Delivery"),
            ("GIT_AUTHOR_EMAIL", "delivery@tofu.local"),
            ("GIT_COMMITTER_NAME", "Tofu Workspace Delivery"),
            ("GIT_COMMITTER_EMAIL", "delivery@tofu.local"),
        ];
        let commit = cl_git(root, &args, env, &identity, None, true)?
            .stdout_str()
            .trim()
            .to_owned();
        let lock = IndexLock::acquire(&index)?;
        if let Some(receipt) = previous_delivery(
            &top,
            &index,
            &record_path,
            &reference,
            base,
            checkpoint,
            env,
        )? {
            return Ok(receipt);
        }
        if linear_checkpoint(root, env)? != commit_delivery {
            return Err(ProjectError::workspace_busy(
                "The repository delivery policy changed during preparation",
            ));
        }
        let revalidation = cl_revalidate_rust(
            &top,
            &branch,
            &head,
            &paths(steps),
            &Map::new(),
            &[],
            &[],
            env,
        )?;
        if !ok(&revalidation) {
            if revalidation["status"] == "replan" && cl_rev(root, &branch, env)? != head {
                drop(lock);
                continue;
            }
            return Ok(revalidation);
        }
        let index_hash = hash(&read(&index)?);
        let prepared_index = if mode == DeliveryMode::Committed {
            let prepared = prepare_landing_index(
                &index,
                &top,
                &index_entries(steps),
                head.len(),
                std::process::id(),
                env,
            )?;
            Some(read(&prepared.0)?)
        } else {
            None
        };
        let record = PendingLanding {
            branch_ref: branch,
            head,
            commit,
            source: checkpoint.to_owned(),
            index_before: index_hash.clone(),
            index_after: prepared_index
                .as_ref()
                .map(|bytes| hash(bytes))
                .unwrap_or(index_hash),
            prepared_index: prepared_index
                .as_deref()
                .map(encode_b64)
                .unwrap_or_default(),
            steps: steps.clone(),
            state: LandingState::AbortedBeforeMutation,
            input_snapshot: false,
            managed_admin: Vec::new(),
            delivery_ref: Some(reference),
            delivery_mode: mode,
        };
        write_record(&record_path, &record)?;
        return settle_attempt(
            &top,
            &index,
            &record_path,
            &record,
            finish_fresh(
                &top,
                &index,
                &record_path,
                &record,
                prepared_index.as_deref(),
                env,
            ),
            env,
        );
    }
}

fn delivery_branch(root: &Path, env: &HashMap<String, String>) -> ProjectResult<String> {
    let branch = cl_git(
        root,
        &["symbolic-ref", "--quiet", "--no-recurse", "HEAD"],
        env,
        &[],
        None,
        false,
    )?;
    let name = branch.stdout_str();
    let name = name.trim();
    if branch.code != 0
        || !name.starts_with("refs/heads/")
        || cl_git(
            root,
            &["symbolic-ref", "--quiet", name],
            env,
            &[],
            None,
            false,
        )?
        .code
            != 1
    {
        return Err(ProjectError::workspace_busy(
            "Assignment delivery requires an attached, direct branch",
        ));
    }
    Ok(name.to_owned())
}

fn delivery_message(base: &str, checkpoint: &str) -> String {
    format!("Record worktree delivery\n\nTofu-Base: {base}\nTofu-Checkpoint: {checkpoint}")
}

fn committed_trailer(base: &str, mode: DeliveryMode) -> String {
    let mode = if mode == DeliveryMode::Committed {
        "committed"
    } else {
        "unchanged"
    };
    format!("Tofu-Base: {base}\nTofu-Publication: {mode}")
}

pub(super) fn publish_delivery_ref(
    root: &Path,
    record: &PendingLanding,
    reference: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let branch = delivery_branch(root, env)?;
    if branch != record.branch_ref {
        return Err(ProjectError::workspace_busy(
            "The checkout changed branches during assignment delivery",
        ));
    }
    let branch_operation = if record.delivery_mode == DeliveryMode::Committed {
        format!("update {branch} {} {}", record.commit, record.head)
    } else {
        format!("verify {branch} {}", record.head)
    };
    let update = format!(
        "option no-deref\n{branch_operation}\noption no-deref\ncreate {reference} {}\n",
        record.commit
    );
    cl_git(
        root,
        &["update-ref", "-m", "tofu assignment delivery", "--stdin"],
        env,
        &[],
        Some(update.as_bytes()),
        true,
    )?;
    Ok(())
}

pub(super) fn delivery_receipt(
    root: &Path,
    mode: DeliveryMode,
    commit: &str,
    head: &str,
    checkpoint: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if !mode.is_working_tree() {
        let published = if mode == DeliveryMode::Committed {
            commit
        } else {
            head
        };
        let branch = delivery_branch(root, env)?;
        if cl_git(
            root,
            &["merge-base", "--is-ancestor", published, &branch],
            env,
            &[],
            None,
            false,
        )?
        .code
            != 0
        {
            return Err(ProjectError::workspace_busy(
                "The canonical branch no longer contains the reviewed delivery",
            ));
        }
    }
    Ok(
        json!({"status":"delivered","mode":mode,"commit":commit,"previous_head":head,"source":checkpoint}),
    )
}

fn previous_delivery(
    top: &str,
    index: &Path,
    record_path: &Path,
    reference: &str,
    base: &str,
    checkpoint: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Value>> {
    let root = Path::new(top);
    if managed_adoption::pending(root) || input_snapshot::policy_journal_path(index).exists() {
        return Err(ProjectError::workspace_busy(
            "Managed workspace recovery is pending",
        ));
    }
    let existing = if record_path.exists() {
        let record: PendingLanding = serde_json::from_slice(&read(record_path)?)
            .map_err(|error| landing_err(format!("invalid landing recovery record: {error}")))?;
        if record.delivery_ref.as_deref() != Some(reference) || record.source != checkpoint {
            return Err(ProjectError::workspace_busy(
                "Another checkout change requires recovery",
            ));
        }
        Some((record.commit.clone(), Some(record)))
    } else {
        delivery_ref(root, reference, env)?.map(|commit| (commit, None))
    };
    let Some((commit, pending)) = existing else {
        return Ok(None);
    };
    let proof = cl_git(
        root,
        &["show", "-s", "--format=%B", &commit],
        env,
        &[],
        None,
        true,
    )?;
    let proof = proof.stdout_str();
    let proof = proof.trim_end();
    let mode = if proof == delivery_message(base, checkpoint) {
        Some(DeliveryMode::WorkingTree)
    } else if proof
        .lines()
        .any(|line| line == format!("Tofu-Checkpoint: {checkpoint}"))
    {
        [DeliveryMode::Committed, DeliveryMode::Unchanged]
            .into_iter()
            .find(|mode| proof.ends_with(&committed_trailer(base, *mode)))
    } else {
        None
    };
    let Some(mode) = mode else {
        return Err(landing_err(
            "worktree delivery receipt belongs to another checkpoint",
        ));
    };
    if let Some(record) = pending {
        if record.delivery_mode != mode {
            return Err(landing_err(
                "Assignment delivery recovery mode differs from its Git witness",
            ));
        }
        return finish(top, index, record_path, &record, env).map(Some);
    }
    let head = cl_rev(root, &format!("{commit}^1"), env)?;
    delivery_receipt(root, mode, &commit, &head, checkpoint, env).map(Some)
}
