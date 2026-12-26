//! Worker git worktree preparation, branch landing, and integration-ref fallback.

use super::*;

pub(in crate::engine::tools) fn fallback_land_to_integration_ref(
    project_path: &Path,
    branch: &str,
    env: &std::collections::HashMap<String, String>,
) -> Result<LandOutcome, LandFailure> {
    let receipt = tofu_project::git_landing_engine::land_to_integration_ref_with_env(
        project_path,
        branch,
        "",
        env,
    )
    .map_err(|err| LandFailure {
        error: "merge_failed",
        detail: format!("integration-ref landing failed for {branch}: {err}"),
        branch_tip: None,
        base: None,
    })?;
    let base = receipt["base"]
        .as_str()
        .or_else(|| receipt["canonicalHead"].as_str())
        .unwrap_or("")
        .to_owned();
    let branch_tip = receipt["branchTip"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let integration_ref = receipt["integrationRef"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let canonical_overlap_paths: Vec<String> = receipt["canonicalOverlapPaths"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let canonical_synced = receipt["canonicalSynced"].as_bool().unwrap_or(false);
    match receipt["status"].as_str() {
        Some("landed_integration") => {
            let merge_commit = receipt["mergeCommit"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| LandFailure {
                    error: "merged_head_unavailable",
                    detail: format!(
                        "integration-ref landing of {branch} succeeded without mergeCommit"
                    ),
                    branch_tip: branch_tip.clone(),
                    base: (!base.is_empty()).then_some(base.clone()),
                })?;
            let tip = branch_tip.unwrap_or_else(|| merge_commit.clone());
            let int_ref_label = integration_ref
                .as_deref()
                .unwrap_or("refs/heads/tofu/integration/main");
            let overlap_clause = if canonical_overlap_paths.is_empty() {
                String::new()
            } else {
                format!(
                    "; canonical checkout preserved with {} overlapping local edit(s): [{}]",
                    canonical_overlap_paths.len(),
                    canonical_overlap_paths.join(", ")
                )
            };
            Ok(LandOutcome {
                landed: true,
                already_merged: false,
                landed_sha: Some(merge_commit.clone()),
                branch_tip: tip,
                base,
                reason: None,
                note: format!(
                    "Merged {branch} onto integration ref {int_ref_label} (verified {merge_commit}, zero working-tree mutation{overlap_clause})"
                ),
                landed_tier: "integration_ref",
                integration_ref,
                canonical_synced,
                canonical_overlap_paths,
            })
        }
        Some("already-merged") => {
            let tip = branch_tip.unwrap_or_else(|| base.clone());
            let reason = receipt["reason"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("branch {branch} has no commits beyond base; nothing to land")
                });
            Ok(LandOutcome {
                landed: false,
                already_merged: true,
                landed_sha: None,
                branch_tip: tip,
                base: base.clone(),
                reason: Some(reason),
                note: format!(
                    "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                    project_path.display()
                ),
                landed_tier: if canonical_synced {
                    "canonical"
                } else {
                    "integration_ref"
                },
                integration_ref,
                canonical_synced,
                canonical_overlap_paths,
            })
        }
        Some("branch_tip_unavailable") => Err(LandFailure {
            error: "branch_tip_unavailable",
            detail: receipt["reason"]
                .as_str()
                .unwrap_or("branch tip unavailable")
                .to_owned(),
            branch_tip: None,
            base: (!base.is_empty()).then_some(base),
        }),
        _ => {
            let reason = receipt["reason"]
                .as_str()
                .unwrap_or("integration_landing_refused");
            let paths = receipt["paths"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let mut detail = format!("landing refused ({reason})");
            if !paths.is_empty() {
                detail.push_str(&format!(": [{paths}]"));
            }
            Err(LandFailure {
                error: "merge_failed",
                detail,
                branch_tip,
                base: (!base.is_empty()).then_some(base),
            })
        }
    }
}

/// Land a Worker branch into the canonical checkout in-process through the
/// unified transactional `tofu_project::git_landing_engine::queue::LandingQueue`
/// / `publication::land`, automatically falling back to Layer 1 zero-mutation
/// `land_to_integration_ref` (`refs/heads/tofu/integration/<slug>`) whenever
/// the canonical checkout has overlapping dirty local edits, target-write
/// denials, or a stale binary pin — so multi-wave autonomous work never stalls
/// on a dirty human checkout.
pub(in crate::engine::tools) fn land_worker_branch(
    project_path: &Path,
    branch: &str,
    assignment_id: &str,
    owner: &str,
    user_id: i64,
) -> Result<LandOutcome, LandFailure> {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();

    match tofu_project::git_landing_engine::queue::LandingQueue::open(project_path, env.clone()) {
        Ok(queue) => match queue.land_branch(branch, owner, user_id) {
            Ok(receipt) => {
                match interpret_landing_receipt(project_path, branch, receipt, "landing queue") {
                    Ok(outcome) => Ok(outcome),
                    Err(fail) if should_fallback_to_integration_ref(&fail.detail) => {
                        fallback_land_to_integration_ref(project_path, branch, &env)
                    }
                    Err(fail) => Err(fail),
                }
            }
            Err(err) => {
                let err_text = err.to_string();
                if should_fallback_to_integration_ref(&err_text) {
                    return fallback_land_to_integration_ref(project_path, branch, &env);
                }
                Err(LandFailure {
                    error: "merge_failed",
                    detail: err_text,
                    branch_tip: None,
                    base: None,
                })
            }
        },
        Err(open_err) => {
            let err_text = open_err.to_string();
            let detached = git_output(project_path, &["symbolic-ref", "--quiet", "HEAD"]).is_err();
            if detached {
                return land_worker_branch_detached(project_path, branch, assignment_id);
            }
            if should_fallback_to_integration_ref(&err_text) {
                return fallback_land_to_integration_ref(project_path, branch, &env);
            }
            if err_text.contains("different integration checkout") {
                let base = git_output(project_path, &["rev-parse", "HEAD"]).map_err(|err| {
                    LandFailure {
                        error: "base_head_unavailable",
                        detail: format!(
                            "cannot resolve HEAD in {} before landing {branch}: {err}",
                            project_path.display()
                        ),
                        branch_tip: None,
                        base: None,
                    }
                })?;
                let branch_tip = git_output(
                    project_path,
                    &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
                )
                .map_err(|err| LandFailure {
                    error: "branch_tip_unavailable",
                    detail: format!(
                        "cannot resolve branch tip {branch:?} in {}: {err}",
                        project_path.display()
                    ),
                    branch_tip: None,
                    base: Some(base.clone()),
                })?;
                if branch_tip == base
                    || git_is_ancestor(project_path, &branch_tip, "HEAD").map_err(|err| {
                        LandFailure {
                            error: "ancestor_check_failed",
                            detail: err,
                            branch_tip: Some(branch_tip.clone()),
                            base: Some(base.clone()),
                        }
                    })?
                {
                    return Ok(LandOutcome {
                        landed: false,
                        already_merged: true,
                        landed_sha: None,
                        reason: Some(format!(
                            "branch {branch} has no commits beyond base; nothing to land"
                        )),
                        note: format!(
                            "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                            project_path.display()
                        ),
                        branch_tip,
                        base,
                        landed_tier: "canonical",
                        integration_ref: None,
                        canonical_synced: true,
                        canonical_overlap_paths: Vec::new(),
                    });
                }
                match tofu_project::git_landing_engine::publication::land(
                    project_path,
                    branch,
                    &env,
                ) {
                    Ok(mut receipt) => {
                        if let Some(obj) = receipt.as_object_mut() {
                            obj.entry("base".to_owned()).or_insert_with(|| json!(base));
                            obj.entry("branch_tip".to_owned())
                                .or_insert_with(|| json!(branch_tip));
                        }
                        match interpret_landing_receipt(
                            project_path,
                            branch,
                            receipt,
                            "transactional publisher",
                        ) {
                            Ok(outcome) => return Ok(outcome),
                            Err(fail) if should_fallback_to_integration_ref(&fail.detail) => {
                                return fallback_land_to_integration_ref(
                                    project_path,
                                    branch,
                                    &env,
                                );
                            }
                            Err(fail) => return Err(fail),
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if should_fallback_to_integration_ref(&msg) {
                            return fallback_land_to_integration_ref(project_path, branch, &env);
                        }
                        return Err(LandFailure {
                            error: "merge_failed",
                            detail: msg,
                            branch_tip: Some(branch_tip),
                            base: Some(base),
                        });
                    }
                }
            }
            Err(LandFailure {
                error: "base_head_unavailable",
                detail: format!(
                    "cannot open landing queue in {} before landing {branch}: {err_text}",
                    project_path.display()
                ),
                branch_tip: None,
                base: None,
            })
        }
    }
}

pub(in crate::engine::tools) fn interpret_landing_receipt(
    project_path: &Path,
    branch: &str,
    receipt: Value,
    source_label: &str,
) -> Result<LandOutcome, LandFailure> {
    let base = receipt["base"].as_str().unwrap_or("").to_owned();
    let branch_tip = receipt["branch_tip"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match receipt["status"].as_str() {
        Some("branch_tip_unavailable") => Err(LandFailure {
            error: "branch_tip_unavailable",
            detail: receipt["reason"]
                .as_str()
                .unwrap_or("branch tip unavailable")
                .to_owned(),
            branch_tip: None,
            base: (!base.is_empty()).then_some(base),
        }),
        Some("already-merged") => {
            let tip = branch_tip.unwrap_or_else(|| base.clone());
            let reason = receipt["reason"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("branch {branch} has no commits beyond base; nothing to land")
                });
            Ok(LandOutcome {
                landed: false,
                already_merged: true,
                landed_sha: None,
                reason: Some(reason),
                note: format!(
                    "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                    project_path.display()
                ),
                branch_tip: tip,
                base,
                landed_tier: "canonical",
                integration_ref: None,
                canonical_synced: true,
                canonical_overlap_paths: Vec::new(),
            })
        }
        Some("landed" | "ok") => {
            let merged_head = receipt["commit"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .map(Ok)
                .unwrap_or_else(|| git_output(project_path, &["rev-parse", "HEAD"]))
                .map_err(|err| LandFailure {
                    error: "merged_head_unavailable",
                    detail: format!(
                        "landing of {branch} into {} succeeded but HEAD is unreadable: {err}",
                        project_path.display()
                    ),
                    branch_tip: branch_tip.clone(),
                    base: (!base.is_empty()).then_some(base.clone()),
                })?;
            let tip = branch_tip.unwrap_or_else(|| merged_head.clone());
            let verified =
                git_is_ancestor(project_path, &tip, "HEAD").map_err(|err| LandFailure {
                    error: "ancestor_check_failed",
                    detail: err,
                    branch_tip: Some(tip.clone()),
                    base: (!base.is_empty()).then_some(base.clone()),
                })?;
            if !verified || merged_head == base {
                return Err(LandFailure {
                    error: "merge_unverified",
                    detail: format!(
                        "landing of {branch} did not advance HEAD cleanly: branch tip \
                         {tip} is not an ancestor of HEAD {merged_head} (base {base})"
                    ),
                    branch_tip: Some(tip),
                    base: (!base.is_empty()).then_some(base),
                });
            }
            Ok(LandOutcome {
                landed: true,
                already_merged: false,
                landed_sha: Some(merged_head.clone()),
                branch_tip: tip,
                base,
                reason: None,
                note: format!(
                    "Merged {branch} into {} (verified {merged_head}, {source_label})",
                    project_path.display(),
                ),
                landed_tier: "canonical",
                integration_ref: None,
                canonical_synced: true,
                canonical_overlap_paths: Vec::new(),
            })
        }
        Some("refused") => {
            let reason = receipt["reason"].as_str().unwrap_or("landing_refused");
            let advice = receipt["advice"].as_str().unwrap_or("");
            let paths = receipt["paths"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let mut detail = format!("landing refused ({reason})");
            if !paths.is_empty() {
                detail.push_str(&format!(": [{paths}]"));
            }
            if !advice.is_empty() {
                detail.push_str(&format!(" — {advice}"));
            }
            Err(LandFailure {
                error: "merge_failed",
                detail,
                branch_tip,
                base: (!base.is_empty()).then_some(base),
            })
        }
        other => Err(LandFailure {
            error: "merge_failed",
            detail: format!(
                "unexpected landing publication status {:?}: {}",
                other, receipt
            ),
            branch_tip,
            base: (!base.is_empty()).then_some(base),
        }),
    }
}

pub(in crate::engine::tools) fn land_worker_branch_detached(
    project_path: &Path,
    branch: &str,
    assignment_id: &str,
) -> Result<LandOutcome, LandFailure> {
    let base = git_output(project_path, &["rev-parse", "HEAD"]).map_err(|err| LandFailure {
        error: "base_head_unavailable",
        detail: format!(
            "cannot resolve HEAD in {} before landing {branch}: {err}",
            project_path.display()
        ),
        branch_tip: None,
        base: None,
    })?;
    let branch_tip = git_output(
        project_path,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )
    .map_err(|err| LandFailure {
        error: "branch_tip_unavailable",
        detail: format!(
            "cannot resolve branch tip {branch:?} in {}: {err}",
            project_path.display()
        ),
        branch_tip: None,
        base: Some(base.clone()),
    })?;
    if branch_tip == base
        || git_is_ancestor(project_path, &branch_tip, "HEAD").map_err(|err| LandFailure {
            error: "ancestor_check_failed",
            detail: err,
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        })?
    {
        return Ok(LandOutcome {
            landed: false,
            already_merged: true,
            landed_sha: None,
            reason: Some(format!(
                "branch {branch} has no commits beyond base; nothing to land"
            )),
            note: format!(
                "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                project_path.display()
            ),
            branch_tip,
            base,
            landed_tier: "canonical",
            integration_ref: None,
            canonical_synced: true,
            canonical_overlap_paths: Vec::new(),
        });
    }
    git_output(
        project_path,
        &[
            "merge",
            "--no-ff",
            branch,
            "-m",
            &format!("Merge worker assignment {assignment_id} ({branch})"),
        ],
    )
    .map_err(|err| {
        let _ = git_output(project_path, &["merge", "--abort"]);
        LandFailure {
            error: "merge_failed",
            detail: err,
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        }
    })?;
    let merged_head =
        git_output(project_path, &["rev-parse", "HEAD"]).map_err(|err| LandFailure {
            error: "merged_head_unavailable",
            detail: format!(
                "merge of {branch} into {} succeeded but HEAD is unreadable: {err}",
                project_path.display()
            ),
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        })?;
    let verified =
        git_is_ancestor(project_path, &branch_tip, "HEAD").map_err(|err| LandFailure {
            error: "ancestor_check_failed",
            detail: err,
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        })?;
    if !verified || merged_head == base {
        return Err(LandFailure {
            error: "merge_unverified",
            detail: format!(
                "git merge of {branch} exited 0 but the landing is not verifiable: branch tip \
                 {branch_tip} is not an ancestor of HEAD {merged_head} (base {base})"
            ),
            branch_tip: Some(branch_tip),
            base: Some(base),
        });
    }
    Ok(LandOutcome {
        landed: true,
        already_merged: false,
        landed_sha: Some(merged_head.clone()),
        branch_tip,
        base,
        reason: None,
        note: format!(
            "Merged {branch} into {} (verified {merged_head}, detached HEAD)",
            project_path.display()
        ),
        landed_tier: "canonical",
        integration_ref: None,
        canonical_synced: true,
        canonical_overlap_paths: Vec::new(),
    })
}

/// List uncommitted tracked/untracked paths inside a worker worktree.
pub(in crate::engine::tools) fn worktree_dirty_paths(workspace: &Path) -> Vec<String> {
    if !workspace.is_dir() || !is_git_repo(workspace) {
        return Vec::new();
    }
    git_output(workspace, &["status", "--porcelain"])
        .map(|out| {
            out.lines()
                .map(str::trim_end)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Returns `true` only for managed isolated worker worktrees under
/// `.../worktrees/asgn-*`, `<parent>/.tofu-worktrees/<repo_hash>/asgn-*`,
/// `$TOFU_WORKTREE_ROOT/<repo_hash>/asgn-*`, or `tofu-worktrees-<uid>/asgn-*`
/// so cleanup can NEVER delete a canonical checkout.
pub(in crate::engine::tools) fn is_managed_worker_worktree(
    project_path: &Path,
    workspace: &Path,
) -> bool {
    let norm_proj = normalize_project_path(&project_path.to_string_lossy());
    let norm_ws = normalize_project_path(&workspace.to_string_lossy());
    if norm_ws.is_empty() || norm_ws == norm_proj {
        return false;
    }
    let Some(name) = workspace.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(parent) = workspace.parent() else {
        return false;
    };
    let Some(parent_name) = parent.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !name.starts_with("asgn-") {
        return false;
    }
    if parent_name == "worktrees" || parent_name == ".tofu-worktrees" {
        return true;
    }
    if parent
        .parent()
        .and_then(|gp| gp.file_name())
        .and_then(|s| s.to_str())
        == Some(".tofu-worktrees")
    {
        return true;
    }
    if let Ok(raw_root) = std::env::var("TOFU_WORKTREE_ROOT") {
        let trimmed = raw_root.trim();
        if !trimmed.is_empty() {
            let root = std::fs::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
            let ws_real =
                std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            if ws_real.starts_with(&root) {
                return true;
            }
        }
    }
    #[cfg(unix)]
    {
        parent_name
            .strip_prefix("tofu-worktrees-")
            .is_some_and(|raw_uid| {
                current_unix_uid(&std::env::temp_dir()).is_ok_and(|uid| raw_uid == uid.to_string())
            })
    }
    #[cfg(not(unix))]
    {
        parent_name == "tofu-worktrees"
    }
}

/// Safely reclaim a clean managed worker worktree (and optionally delete its
/// merged `worker/asgn-*` branch with safe `git branch -d`, or force-delete an
/// unused rollback branch). Never deletes a worktree that still has uncommitted
/// edits unless `force_rollback` is true (failed spawn before any worker ran).
///
/// Uses an atomic sibling rename + narrow `git_lanes_engine::repo_admin_lock`
/// around `worktree prune` & `branch -d/-D` so recursive directory removal runs
/// completely unlocked without blocking concurrent worker creation.
pub(in crate::engine::tools) fn cleanup_managed_worker_worktree(
    project_path: &Path,
    workspace: &Path,
    branch: Option<&str>,
    delete_merged_branch: bool,
    force_rollback: bool,
) -> Value {
    if !is_managed_worker_worktree(project_path, workspace) {
        return json!({"cleaned": false, "reason": "not_managed_worktree"});
    }
    if !workspace.exists() {
        return json!({"cleaned": false, "reason": "already_absent"});
    }
    if !force_rollback {
        let Ok(raw_status) = git_output(
            workspace,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        ) else {
            return json!({
                "cleaned": false,
                "reason": "status_probe_failed",
            });
        };
        if !raw_status.is_empty() {
            let dirty_count = worktree_dirty_paths(workspace).len();
            return json!({
                "cleaned": false,
                "reason": "dirty_worktree_retained",
                "dirty_count": dirty_count,
            });
        }
    }
    let repo_lock = worktree_repo_lock(project_path);
    let staged_dir = workspace.parent().and_then(|parent| {
        let name = workspace.file_name()?.to_str()?;
        let staged = parent.join(format!(".removing-{name}-{}", now_unix_ms()));
        std::fs::rename(workspace, &staged).ok().map(|()| staged)
    });
    let (removed, branch_deleted) = if let Some(ref staged) = staged_dir {
        let mut branch_deleted = false;
        {
            let _guard = repo_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = git_output(project_path, &["worktree", "prune"]);
            if let Some(b) = branch.filter(|b| b.starts_with("worker/asgn-")) {
                if force_rollback {
                    branch_deleted = git_output(project_path, &["branch", "-D", b]).is_ok();
                } else if delete_merged_branch {
                    branch_deleted = git_output(project_path, &["branch", "-d", b]).is_ok();
                }
            }
        }
        let _ = std::fs::remove_dir_all(staged);
        (true, branch_deleted)
    } else {
        let _guard = repo_lock.lock().unwrap_or_else(|e| e.into_inner());
        let ws_str = workspace.to_string_lossy().into_owned();
        let mut rm_args = vec!["worktree", "remove"];
        if force_rollback {
            rm_args.push("--force");
        }
        rm_args.push(&ws_str);
        let removed = git_output(project_path, &rm_args).is_ok();
        let _ = git_output(project_path, &["worktree", "prune"]);
        let mut branch_deleted = false;
        if removed {
            if let Some(b) = branch.filter(|b| b.starts_with("worker/asgn-")) {
                if force_rollback {
                    branch_deleted = git_output(project_path, &["branch", "-D", b]).is_ok();
                } else if delete_merged_branch {
                    // Safe `-d`: git itself refuses unless `b` is merged into HEAD.
                    branch_deleted = git_output(project_path, &["branch", "-d", b]).is_ok();
                }
            }
        }
        (removed, branch_deleted)
    };
    json!({
        "cleaned": removed,
        "branch_deleted": branch_deleted,
    })
}

/// Fail-closed check: returns `Ok(true)` only when the worker worktree's `HEAD`
/// (and `branch`, if it still resolves to a commit) are strictly ancestors of
/// `project_path`'s `HEAD`. Any Git probe error or unmerged commit returns
/// `Err` / `Ok(false)` so work is never discarded.
pub(in crate::engine::tools) fn worker_worktree_is_merged_into_head(
    project_path: &Path,
    workspace: &Path,
    branch: Option<&str>,
) -> Result<bool, &'static str> {
    if !is_git_repo(project_path) || !is_git_repo(workspace) {
        return Err("not_a_git_repo");
    }
    let wt_head = git_output(workspace, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|_| "ancestry_probe_failed")?;
    if !git_is_ancestor(project_path, &wt_head, "HEAD").map_err(|_| "ancestry_probe_failed")? {
        return Ok(false);
    }
    if let Some(b) = branch.filter(|b| !b.trim().is_empty()) {
        if let Ok(branch_tip) = git_output(
            project_path,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{b}^{{commit}}"),
            ],
        ) {
            if !git_is_ancestor(project_path, &branch_tip, "HEAD")
                .map_err(|_| "ancestry_probe_failed")?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Clean up a settled managed worker worktree strictly when it is clean AND
/// fully merged into `project_path`'s `HEAD` (zero unmerged commits).
pub(in crate::engine::tools) fn cleanup_settled_worker_worktree_if_merged(
    project_path: &Path,
    workspace: &Path,
    branch: Option<&str>,
    delete_merged_branch: bool,
) -> Value {
    if !is_managed_worker_worktree(project_path, workspace) {
        return json!({"cleaned": false, "reason": "not_managed_worktree"});
    }
    if !workspace.exists() {
        return json!({"cleaned": false, "reason": "already_absent"});
    }
    match worker_worktree_is_merged_into_head(project_path, workspace, branch) {
        Ok(true) => cleanup_managed_worker_worktree(
            project_path,
            workspace,
            branch,
            delete_merged_branch,
            false,
        ),
        Ok(false) => json!({"cleaned": false, "reason": "unmerged_commits_retained"}),
        Err(reason) => json!({"cleaned": false, "reason": reason}),
    }
}

pub(in crate::engine::tools) fn worktree_repo_lock(project_path: &Path) -> Arc<Mutex<()>> {
    tofu_project::git_lanes_engine::repo_admin_lock(project_path)
}

#[cfg(unix)]
pub(in crate::engine::tools) fn current_unix_uid(temp_dir: &Path) -> std::io::Result<u32> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return Ok(meta.uid());
    }
    let probe =
        crate::engine::tools::domain_cli::create_private_temp_dir_in(temp_dir, "tofu-uid-")?;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(probe.path())?;
    Ok(dir.metadata()?.uid())
}

#[cfg(unix)]
pub(in crate::engine::tools) fn ensure_private_worktree_fallback_dir(
    temp_dir: &Path,
    expected_uid: u32,
) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};

    let path = temp_dir.join(format!("tofu-worktrees-{expected_uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worktree fallback path is not a directory",
        ));
    }
    if meta.uid() != expected_uid || (meta.mode() & 0o077) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "worktree fallback directory {} must be owned by uid {expected_uid} with private mode 0700 (found uid {}, mode {:04o})",
                path.display(),
                meta.uid(),
                meta.mode() & 0o7777
            ),
        ));
    }
    Ok(path)
}

pub(in crate::engine::tools) fn prepare_worktree_fallback_parent() -> std::io::Result<PathBuf> {
    let temp_dir = std::env::temp_dir();
    #[cfg(unix)]
    {
        let uid = current_unix_uid(&temp_dir)?;
        ensure_private_worktree_fallback_dir(&temp_dir, uid)
    }
    #[cfg(not(unix))]
    {
        let path = temp_dir.join("tofu-worktrees");
        match std::fs::DirBuilder::new().create(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "worktree fallback path is not a directory",
            ));
        }
        Ok(path)
    }
}

pub(in crate::engine::tools) fn managed_worktree_base_dir(
    project_path: &Path,
    data_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let canon_repo =
        std::fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    let repo_hash = {
        let norm = normalize_project_path(&canon_repo.to_string_lossy());
        let hex = sha256_hex(norm.as_bytes());
        hex[..16.min(hex.len())].to_owned()
    };

    if let Some(root) = data_root {
        let canon_data = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if canon_data.starts_with(&canon_repo) {
            // `data_root` lives inside `canonical_repo` (e.g. `<repo>/data`):
            // place managed worktrees outside the repo root so Cargo/git/ripgrep
            // scans inside the canonical checkout never recurse into worktrees.
            let external_base = match std::env::var("TOFU_WORKTREE_ROOT") {
                Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
                _ => match canon_repo.parent() {
                    Some(parent) => parent.join(".tofu-worktrees"),
                    None => prepare_worktree_fallback_parent().map_err(|err| {
                        format!("Cannot create private fallback worktree directory: {err}")
                    })?,
                },
            };
            return Ok(external_base.join(repo_hash));
        }
        return Ok(root.join("worktrees"));
    }

    if let Ok(raw) = std::env::var("TOFU_WORKTREE_ROOT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join(repo_hash));
        }
    }
    prepare_worktree_fallback_parent()
        .map_err(|err| format!("Cannot create private fallback worktree directory: {err}"))
}

fn resolve_git_common_dir(dir: &Path) -> Result<PathBuf, String> {
    let raw = git_output(dir, &["rev-parse", "--git-common-dir"])?;
    let path = PathBuf::from(&raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        dir.join(path)
    };
    std::fs::canonicalize(&resolved).map_err(|err| {
        format!(
            "cannot canonicalize git common dir {}: {err}",
            resolved.display()
        )
    })
}

fn validate_existing_worker_worktree(
    project_path: &Path,
    worktree_dir: &Path,
    expected_branch: &str,
    base_sha: &str,
    require_base_ancestor: bool,
) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(worktree_dir)
        .map_err(|err| format!("cannot stat existing worktree path: {err}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("existing worktree path is not a regular directory".to_owned());
    }
    let canon_wt = std::fs::canonicalize(worktree_dir)
        .map_err(|err| format!("cannot canonicalize existing worktree path: {err}"))?;
    let toplevel = git_output(worktree_dir, &["rev-parse", "--show-toplevel"])
        .map_err(|err| format!("existing path is not a valid git worktree: {err}"))?;
    let canon_top = std::fs::canonicalize(&toplevel).unwrap_or_else(|_| PathBuf::from(&toplevel));
    if canon_top != canon_wt {
        return Err(format!(
            "existing directory is not a worktree root (toplevel `{}` != `{}`)",
            canon_top.display(),
            canon_wt.display()
        ));
    }
    let wt_common = resolve_git_common_dir(worktree_dir)?;
    let repo_common = resolve_git_common_dir(project_path)?;
    if wt_common != repo_common {
        return Err(format!(
            "existing worktree belongs to a different repository (`{}` != `{}`)",
            wt_common.display(),
            repo_common.display()
        ));
    }
    let current_branch = git_output(
        worktree_dir,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .map_err(|_| format!("existing worktree is detached or missing branch `{expected_branch}`"))?;
    if current_branch != expected_branch {
        return Err(format!(
            "existing worktree is on branch `{current_branch}`, expected `{expected_branch}`"
        ));
    }
    let wt_head = git_output(worktree_dir, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|err| format!("existing worktree HEAD is unreadable: {err}"))?;
    if require_base_ancestor && !git_is_ancestor(worktree_dir, base_sha, &wt_head)? {
        return Err(format!(
            "existing worktree HEAD `{wt_head}` does not contain required base commit `{base_sha}`"
        ));
    }
    Ok(())
}

pub(in crate::engine::tools) fn prepare_worker_workspace_from_ref(
    project_path: &Path,
    data_root: Option<&Path>,
    assignment_id: &str,
    use_worktree: bool,
    read_only: bool,
    base_ref: Option<&str>,
) -> Result<(PathBuf, Option<String>, Option<String>), String> {
    if !use_worktree || !is_git_repo(project_path) {
        return Ok((project_path.to_path_buf(), None, None));
    }
    let worktree_parent = match managed_worktree_base_dir(project_path, data_root) {
        Ok(dir) => {
            if let Err(err) = std::fs::create_dir_all(&dir) {
                if !read_only {
                    return Err(format!(
                        "Cannot create worktree directory {} for writable worker {assignment_id}: {err}",
                        dir.display()
                    ));
                }
                return Ok((project_path.to_path_buf(), None, None));
            }
            dir
        }
        Err(err) => {
            if !read_only {
                return Err(format!(
                    "Cannot resolve worktree directory for writable worker {assignment_id}: {err}"
                ));
            }
            return Ok((project_path.to_path_buf(), None, None));
        }
    };
    let worktree_dir = worktree_parent.join(assignment_id);
    let branch = format!("worker/{assignment_id}");
    let explicit_base_ref = base_ref.map(str::trim).filter(|s| !s.is_empty());
    // When no explicit prerequisite base_ref is given, check whether the Layer 1
    // integration ref is strictly ahead of canonical HEAD so multi-wave workers
    // stack onto verified landed work even while the canonical checkout is dirty.
    let integration_ahead_tip = if explicit_base_ref.is_none() {
        tofu_project::git_landing_engine::default_integration_ref_name(project_path)
            .ok()
            .and_then(|int_ref| {
                let int_sha = git_output(
                    project_path,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{int_ref}^{{commit}}"),
                    ],
                )
                .ok()?;
                let head_sha = git_output(project_path, &["rev-parse", "HEAD"]).ok()?;
                if int_sha != head_sha
                    && git_is_ancestor(project_path, &head_sha, &int_sha).unwrap_or(false)
                {
                    Some(int_sha)
                } else {
                    None
                }
            })
    } else {
        None
    };
    let target_ref = explicit_base_ref
        .or(integration_ahead_tip.as_deref())
        .unwrap_or("HEAD");

    // Pin the immutable starting commit before contending for registration.
    // An explicit caller `base_ref` MUST resolve as a commit (fail closed; never
    // silently fall back to HEAD).
    let base_sha = match git_output(
        project_path,
        &["rev-parse", "--verify", &format!("{target_ref}^{{commit}}")],
    )
    .or_else(|err| {
        if explicit_base_ref.is_some() || target_ref == "HEAD" {
            Err(err)
        } else {
            git_output(project_path, &["rev-parse", "HEAD"])
        }
    }) {
        Ok(sha) => sha,
        Err(err) => {
            if explicit_base_ref.is_some() {
                return Err(format!(
                    "Cannot create isolated git worktree for worker {assignment_id} \
                     (explicit base_ref `{target_ref}` failed to resolve in {}): {err}",
                    project_path.display()
                ));
            }
            if !read_only {
                return Err(format!(
                    "Cannot create isolated git worktree for writable worker {assignment_id} \
                     (failed to resolve HEAD in {}): {err}",
                    project_path.display()
                ));
            }
            return Ok((project_path.to_path_buf(), None, None));
        }
    };
    {
        let repo_lock = worktree_repo_lock(project_path);
        let _guard = repo_lock.lock().unwrap_or_else(|p| p.into_inner());
        if std::fs::symlink_metadata(&worktree_dir).is_ok() {
            validate_existing_worker_worktree(
                project_path,
                &worktree_dir,
                &branch,
                &base_sha,
                explicit_base_ref.is_some(),
            )
            .map_err(|reason| {
                format!(
                    "Refusing to reuse invalid existing worktree `{}` for worker {assignment_id}: {reason}",
                    worktree_dir.display()
                )
            })?;
            return Ok((worktree_dir, Some(branch), Some(base_sha)));
        }
        let wt_str = worktree_dir.to_string_lossy().into_owned();
        if let Err(err) = git_output(
            project_path,
            &[
                "worktree",
                "add",
                "--no-checkout",
                &wt_str,
                "-b",
                &branch,
                &base_sha,
            ],
        ) {
            if !read_only {
                return Err(format!(
                    "Failed to create isolated git worktree `{wt_str}` (branch `{branch}`) for \
                     writable worker {assignment_id}; refusing to mutate canonical checkout `{}`: {err}",
                    project_path.display()
                ));
            }
            return Ok((project_path.to_path_buf(), None, Some(base_sha)));
        }
    }

    if let Err(err) = git_output(&worktree_dir, &["checkout", "--force", "HEAD"]) {
        let _ = cleanup_managed_worker_worktree(
            project_path,
            &worktree_dir,
            Some(&branch),
            false,
            true,
        );
        if !read_only {
            return Err(format!(
                "Failed checking out isolated git worktree `{}` (branch `{branch}`): {err}",
                worktree_dir.display()
            ));
        }
        return Ok((project_path.to_path_buf(), None, Some(base_sha)));
    }
    // Bridge ignored dependency directories (`node_modules`, `.venv`, `.pnpm-store`)
    // via the single shared `tofu-project` helper so worker worktrees stay hot.
    tofu_project::git_lanes_engine::bridge_worktree_dependencies(project_path, &worktree_dir);
    Ok((worktree_dir, Some(branch), Some(base_sha)))
}
