//! Parallel multi-root read search (`list_files`, `glob`, `grep_search`) and
//! cross-project read-only root selection for [`ProductionToolPort`].
//!
//! Keeps single-root workspace behavior byte-identical while letting
//! `GlobalRouterL0` (at virtual router home) and multi-root Leads/Workers
//! (`all_roots: true`) search across every owner-registered repository in one
//! parallel call with `.gitignore`-aware ancestor deduplication.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::search::{
    resolve_gitignore_scope, tool_glob_with_cancel, tool_grep_search_with_cancel,
    tool_list_dir_with_cancel, MAX_BATCH_TOTAL_CHARS,
};
use super::tool_role_policy::SessionRole;
use super::{coordination_runtime, fs_ops, ProductionToolPort};
use crate::engine::cancel::CancelToken;

/// Compute the minimal covering set of directories across `roots` so nested
/// projects under an umbrella folder are never walked twice, while preserving
/// any registered child root that an ancestor's `.gitignore` or ignored-dir
/// rule would otherwise hide.
pub(super) fn minimal_covering_search_roots(
    roots: &[PathBuf],
    include_ignored: bool,
) -> Vec<PathBuf> {
    let mut canonical: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(canon) = fs::canonicalize(root) else {
            continue;
        };
        if !canon.is_dir() || canonical.contains(&canon) {
            continue;
        }
        canonical.push(canon);
    }
    canonical.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    let mut covering: Vec<PathBuf> = Vec::new();
    for candidate in canonical {
        let covered = covering.iter().any(|ancestor| {
            candidate.starts_with(ancestor)
                && !resolve_gitignore_scope(ancestor, &candidate, include_ignored).2
        });
        if !covered {
            covering.push(candidate);
        }
    }
    covering
}

fn args_without_path(args: &Value) -> Value {
    let mut cloned = args.clone();
    if let Some(obj) = cloned.as_object_mut() {
        obj.remove("path");
        obj.remove("directory");
    }
    cloned
}

/// Shared parallel multi-root formatter used by `list_files`, `glob`, and `grep_search`.
fn run_parallel_roots<F>(
    roots: &[PathBuf],
    empty_marker: &str,
    empty_all_label: &str,
    empty_footer_noun: &str,
    panic_label: &str,
    run_one: F,
) -> (String, bool)
where
    F: Fn(&Path) -> (String, bool) + Sync,
{
    if roots.is_empty() {
        return (empty_marker.to_owned(), false);
    }
    let outcomes: Vec<(String, bool)> = if roots.len() > 1 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = roots
                .iter()
                .map(|root| {
                    let f = &run_one;
                    scope.spawn(move || f(root))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| (panic_label.to_owned(), true)))
                .collect()
        })
    } else {
        roots.iter().map(|root| run_one(root)).collect()
    };

    let mut sections = Vec::with_capacity(roots.len());
    let mut unmatched = Vec::new();
    let mut any_error = false;
    let mut used_chars = 0usize;
    for (idx, (root, (out, is_err))) in roots.iter().zip(outcomes).enumerate() {
        if is_err {
            any_error = true;
        }
        let trimmed = out.trim();
        if !is_err && (trimmed.is_empty() || trimmed == empty_marker) {
            unmatched.push(root.display().to_string());
            continue;
        }
        let section = format!("=== {} ===\n{}", root.display(), out);
        if used_chars + section.len() > MAX_BATCH_TOTAL_CHARS && !sections.is_empty() {
            sections.push(format!(
                "[{} more roots skipped — output budget exceeded]",
                roots.len().saturating_sub(idx)
            ));
            break;
        }
        used_chars += section.len();
        sections.push(section);
    }
    if sections.is_empty() {
        return (
            format!("({empty_all_label} {} roots)", roots.len()),
            any_error,
        );
    }
    if !unmatched.is_empty() {
        sections.push(format!(
            "[searched {} roots; {} {empty_footer_noun}: {}]",
            roots.len(),
            unmatched.len(),
            unmatched.join(", ")
        ));
    }
    (sections.join("\n\n"), any_error)
}

/// List directories across multiple accessible roots in parallel (one section
/// per root with canonical path header so `read_file` works in one hop).
pub(super) fn tool_list_dir_multi_root_with_cancel(
    roots: &[PathBuf],
    args: &Value,
    cancel: &CancelToken,
) -> (String, bool) {
    let mut unique_roots: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(canon) = fs::canonicalize(root) else {
            continue;
        };
        if canon.is_dir() && !unique_roots.contains(&canon) {
            unique_roots.push(canon);
        }
    }
    if unique_roots.is_empty() {
        return ("(no accessible roots)".into(), false);
    }
    let clean_args = args_without_path(args);
    run_parallel_roots(
        &unique_roots,
        "(empty directory)",
        "empty across",
        "empty roots omitted",
        "Error listing root: worker panicked",
        |root| {
            tool_list_dir_with_cancel(root, &clean_args, cancel, |_, _| {
                Err("Workspace URI listing unsupported in multi-root listing".into())
            })
        },
    )
}

/// Run `glob` across the minimal covering set of accessible roots in parallel.
pub(super) fn tool_glob_multi_root_with_cancel(
    roots: &[PathBuf],
    args: &Value,
    cancel: &CancelToken,
) -> (String, bool) {
    let include_ignored = args
        .get("include_ignored")
        .or_else(|| args.get("includeIgnored"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let covering = minimal_covering_search_roots(roots, include_ignored);
    let clean_args = args_without_path(args);
    run_parallel_roots(
        &covering,
        "(no matching files)",
        "no matching files across",
        "had no matches",
        "Error running glob: worker panicked",
        |root| tool_glob_with_cancel(root, &clean_args, cancel),
    )
}

/// Run `grep_search` across the minimal covering set of accessible roots in parallel.
pub(super) fn tool_grep_search_multi_root_with_cancel(
    roots: &[PathBuf],
    args: &Value,
    cancel: &CancelToken,
) -> (String, bool) {
    let include_ignored = args
        .get("include_ignored")
        .or_else(|| args.get("includeIgnored"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let covering = minimal_covering_search_roots(roots, include_ignored);
    let clean_args = args_without_path(args);
    run_parallel_roots(
        &covering,
        "(no matches)",
        "no matches across",
        "had no matches",
        "Error running grep_search: worker panicked",
        |root| tool_grep_search_with_cancel(root, &clean_args, cancel),
    )
}

impl ProductionToolPort {
    /// Whether this session's primary workspace is the virtual owner router
    /// home (mailbox/policy dir rather than a repo) and therefore defaults
    /// unqualified searches to fan out across registered project roots.
    pub(super) fn is_virtual_home_workspace(&self) -> bool {
        let has_other_roots =
            !self.extra_workspace_roots.is_empty() || !self.read_only_roots.is_empty();
        if !has_other_roots {
            return false;
        }
        self.session_role == SessionRole::GlobalRouterL0
            || coordination_runtime::is_owner_router_home(
                &self.workspace,
                self.data_root.as_deref(),
                self.owner_user_id,
            )
    }

    /// Whether a `list_files` / `glob` / `grep_search` call should fan out
    /// across all accessible roots (`all_roots=true` with no specific `path`,
    /// or omitted `path` on a virtual router-home session).
    pub(super) fn should_search_all_roots(&self, args: &Value) -> bool {
        let explicit_path = args
            .get("path")
            .or_else(|| args.get("directory"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != ".");
        if explicit_path.is_some() {
            return false;
        }
        let explicit_all = args
            .get("all_roots")
            .or_else(|| args.get("allRoots"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if explicit_all {
            return !self.extra_workspace_roots.is_empty() || !self.read_only_roots.is_empty();
        }
        self.is_virtual_home_workspace()
    }

    /// Collect all accessible search roots in priority order.
    pub(super) fn accessible_search_roots(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut push_unique = |root: &Path| {
            if !root.is_dir() {
                return;
            }
            let canon = Self::canonicalize_path_best_effort(root);
            if !out
                .iter()
                .any(|existing: &PathBuf| Self::canonicalize_path_best_effort(existing) == canon)
            {
                out.push(root.to_path_buf());
            }
        };
        if self.is_virtual_home_workspace() {
            for root in self
                .extra_workspace_roots
                .iter()
                .chain(self.read_only_roots.iter())
            {
                push_unique(root);
            }
            push_unique(&self.workspace);
        } else {
            push_unique(&self.workspace);
            for root in self
                .extra_workspace_roots
                .iter()
                .chain(self.read_only_roots.iter())
            {
                push_unique(root);
            }
        }
        out
    }

    /// Whether an absolute path falls inside one of this session's approved read roots.
    pub(super) fn is_inside_approved_read_roots(&self, abs_path: &Path) -> bool {
        if !abs_path.is_absolute() {
            return false;
        }
        let norm_p = Self::canonicalize_path_best_effort(abs_path);
        if Self::matched_root_depth(&norm_p, &self.workspace).is_some() {
            return true;
        }
        for root in self
            .extra_workspace_roots
            .iter()
            .chain(self.read_only_roots.iter())
        {
            if Self::matched_root_depth(&norm_p, root).is_some() {
                return true;
            }
        }
        if let Some(sdir) = &self.tool_output_scratch_dir {
            if Self::matched_root_depth(&norm_p, sdir).is_some() {
                return true;
            }
        }
        if let Some(Ok(lease)) = self.scratch_lease.get() {
            if Self::matched_root_depth(&norm_p, lease.path()).is_some() {
                return true;
            }
        }
        false
    }

    /// Resolve a relative read path missing from `self.workspace` against
    /// approved extra/read-only roots (strictly confined via `resolve_confined_path`).
    pub(super) fn resolve_relative_fallback_root(&self, raw: &str) -> Option<PathBuf> {
        let p = Path::new(raw);
        if raw.trim().is_empty()
            || raw.starts_with("tofu://")
            || p.is_absolute()
            || self.workspace.join(p).exists()
            || (self.extra_workspace_roots.is_empty() && self.read_only_roots.is_empty())
        {
            return None;
        }
        let mut matched: Option<PathBuf> = None;
        for root in self
            .extra_workspace_roots
            .iter()
            .chain(self.read_only_roots.iter())
        {
            if let Ok(resolved) = fs_ops::resolve_confined_path(root, raw) {
                if resolved.exists() {
                    if matched.is_some() && !self.is_virtual_home_workspace() {
                        return None;
                    }
                    matched = Some(root.clone());
                    if self.is_virtual_home_workspace() {
                        break;
                    }
                }
            }
        }
        matched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ports::ToolPort;
    use crate::engine::tools::surface::{
        advertise_role_tools, compose_system_prompt, deferred_role_tool_specs,
        reconcile_turn_tool_surface_with_deferred, ToolSurfaceOptions,
    };
    use crate::engine::types::{ToolCall, ToolRun};
    use serde_json::{json, Map};
    use std::collections::HashSet;

    fn run_tool(port: &ProductionToolPort, name: &str, args: Value) -> (String, bool) {
        let call = ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            arguments: args.to_string(),
        };
        let cancel = CancelToken::new();
        match port.run(&call, &cancel) {
            ToolRun::Finished { output, is_error } => (output, is_error),
            ToolRun::RefusedBeforeEntry { reason } => (reason, true),
            ToolRun::Cancelled { .. } => ("cancelled".into(), true),
            ToolRun::LostAfterEntry { detail } => (detail, true),
            ToolRun::Raised { detail, .. } => (detail, true),
        }
    }

    #[test]
    fn global_router_and_project_lead_multi_root_search_reads_all_projects_and_refuses_sibling_writes(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let router_home = base.join("data/router/7");
        let umbrella = base.join("workspace-umbrella");
        let knowledge = umbrella.join("knowledge-restored");
        let diffusion = umbrella.join("diffusion-restored");
        let acl_unregistered = umbrella.join("acl2027-papers");
        let ignored_child = umbrella.join("ignored-sub");
        let external_lab = base.join("external-lab");

        for dir in [
            &router_home,
            &knowledge,
            &diffusion,
            &acl_unregistered,
            &ignored_child,
            &external_lab,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(umbrella.join(".gitignore"), "ignored-sub/\n").unwrap();
        fs::write(
            umbrella.join("PAPER_PORTFOLIO.md"),
            "ACL2027_SENTINEL: master portfolio index\n",
        )
        .unwrap();
        fs::write(
            knowledge.join("k_paper.tex"),
            "\\title{Knowledge Paper}\n% ACL2027_SENTINEL knowledge\n",
        )
        .unwrap();
        fs::write(
            diffusion.join("d_paper.tex"),
            "\\title{Diffusion Paper}\n% ACL2027_SENTINEL diffusion\n",
        )
        .unwrap();
        fs::write(
            acl_unregistered.join("a_paper.tex"),
            "\\title{ACL Umbrella Paper}\n% ACL2027_SENTINEL acl_umbrella\n",
        )
        .unwrap();
        fs::write(
            ignored_child.join("i_paper.tex"),
            "\\title{Ignored Nested Registered Paper}\n% ACL2027_SENTINEL ignored_registered\n",
        )
        .unwrap();
        fs::write(
            external_lab.join("e_paper.tex"),
            "\\title{External Lab Paper}\n% ACL2027_SENTINEL external\n",
        )
        .unwrap();

        let router_port =
            ProductionToolPort::new(router_home.clone(), 7, "router-multi", None, None)
                .with_session_role(SessionRole::GlobalRouterL0)
                .with_data_root(base.join("data"))
                .with_workspace_roots(
                    vec![],
                    vec![
                        knowledge.clone(),
                        diffusion.clone(),
                        ignored_child.clone(),
                        umbrella.clone(),
                        external_lab.clone(),
                    ],
                );

        let (glob_out, is_err) = run_tool(&router_port, "glob", json!({"pattern": "**/*.tex"}));
        assert!(!is_err, "{glob_out}");
        for expected in [
            "k_paper.tex",
            "d_paper.tex",
            "a_paper.tex",
            "i_paper.tex",
            "e_paper.tex",
        ] {
            assert!(
                glob_out.contains(expected),
                "missing {expected}: {glob_out}"
            );
        }
        assert_eq!(glob_out.matches("k_paper.tex").count(), 1, "{glob_out}");

        let (grep_out, is_err) = run_tool(
            &router_port,
            "grep_search",
            json!({"query": "ACL2027_SENTINEL"}),
        );
        assert!(!is_err, "{grep_out}");
        for expected in [
            "PAPER_PORTFOLIO.md",
            "k_paper.tex",
            "d_paper.tex",
            "a_paper.tex",
            "i_paper.tex",
            "e_paper.tex",
        ] {
            assert!(
                grep_out.contains(expected),
                "missing {expected}: {grep_out}"
            );
        }

        let (list_out, is_err) = run_tool(&router_port, "list_files", json!({}));
        assert!(!is_err, "{list_out}");
        assert!(list_out.contains("PAPER_PORTFOLIO.md"), "{list_out}");
        assert!(list_out.contains("e_paper.tex"), "{list_out}");

        let (rel_read_out, is_err) = run_tool(
            &router_port,
            "read_file",
            json!({"path": "PAPER_PORTFOLIO.md"}),
        );
        assert!(
            !is_err && rel_read_out.contains("master portfolio index"),
            "{rel_read_out}"
        );

        let lead_port = ProductionToolPort::new(knowledge.clone(), 7, "lead-multi", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_workspace_roots(
                vec![],
                vec![diffusion.clone(), umbrella.clone(), external_lab.clone()],
            );

        let (local_glob, is_err) = run_tool(&lead_port, "glob", json!({"pattern": "**/*.tex"}));
        assert!(
            !is_err && local_glob.contains("k_paper.tex"),
            "{local_glob}"
        );
        assert!(
            !local_glob.contains("d_paper.tex") && !local_glob.contains("e_paper.tex"),
            "{local_glob}"
        );

        let (all_glob, is_err) = run_tool(
            &lead_port,
            "glob",
            json!({"pattern": "**/*.tex", "all_roots": true}),
        );
        assert!(!is_err, "{all_glob}");
        for expected in ["k_paper.tex", "d_paper.tex", "a_paper.tex", "e_paper.tex"] {
            assert!(all_glob.contains(expected), "{all_glob}");
        }

        let (batch_ok, is_err) = run_tool(
            &lead_port,
            "read_file",
            json!({
                "paths": [
                    knowledge.join("k_paper.tex").to_string_lossy(),
                    diffusion.join("d_paper.tex").to_string_lossy(),
                    external_lab.join("e_paper.tex").to_string_lossy(),
                ]
            }),
        );
        assert!(
            !is_err
                && batch_ok.contains("Knowledge Paper")
                && batch_ok.contains("Diffusion Paper")
                && batch_ok.contains("External Lab Paper"),
            "{batch_ok}"
        );

        let (batch_escape, is_err) = run_tool(
            &lead_port,
            "read_file",
            json!({
                "paths": [
                    knowledge.join("k_paper.tex").to_string_lossy(),
                    "/etc/hostname",
                ]
            }),
        );
        assert!(
            is_err && batch_escape.contains("escapes workspace root"),
            "{batch_escape}"
        );

        let worker_port = ProductionToolPort::new(knowledge.clone(), 7, "worker-multi", None, None)
            .with_session_role(SessionRole::TaskWorkerL2)
            .with_workspace_roots(
                vec![],
                vec![umbrella.clone(), diffusion.clone(), external_lab.clone()],
            );
        let (write_own, is_err) = run_tool(
            &worker_port,
            "write_file",
            json!({"path": knowledge.join("notes.md").to_string_lossy(), "content": "ok\n"}),
        );
        assert!(!is_err, "{write_own}");

        for forbidden in [
            diffusion.join("hacked.tex"),
            external_lab.join("hacked.tex"),
            umbrella.join("PAPER_PORTFOLIO.md"),
        ] {
            let (write_sib, is_err) = run_tool(
                &worker_port,
                "write_file",
                json!({"path": forbidden.to_string_lossy(), "content": "nope\n"}),
            );
            assert!(
                is_err && write_sib.contains("read-only workspace root"),
                "{}: {write_sib}",
                forbidden.display()
            );
        }
    }

    #[test]
    fn leads_self_heal_legacy_baselines_lacking_eager_read_tools_and_expose_knowledge_search() {
        for (role, role_str, legacy_wire) in [
            (
                SessionRole::GlobalRouterL0,
                "global_router_l0",
                json!([
                    "route_to_project",
                    "delegate_project_work",
                    "get_router_projects"
                ]),
            ),
            (
                SessionRole::ProjectCoordinatorL1,
                "project_coordinator_l1",
                json!(["delegate_project_work", "review_project_work"]),
            ),
        ] {
            let mut cfg = Map::new();
            cfg.insert("sessionRole".into(), json!(role_str));
            let opts = ToolSurfaceOptions {
                role,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: role != SessionRole::GlobalRouterL0,
                conversation_input_allowed: role == SessionRole::GlobalRouterL0,
                has_project_workspace: role != SessionRole::GlobalRouterL0,
                mcp_tools: &[],
            };
            let mut eager = Vec::new();
            advertise_role_tools(&mut eager, &opts);
            let deferred = deferred_role_tool_specs(&opts);
            let deferred_names: HashSet<&str> = deferred
                .iter()
                .filter_map(|s| s["function"]["name"].as_str())
                .collect();
            for ktool in ["knowledge_search", "knowledge_get", "knowledge_list"] {
                assert!(
                    deferred_names.contains(ktool),
                    "{role:?}: {deferred_names:?}"
                );
            }

            let legacy_baseline = json!({
                "schemaVersion": 1,
                "ownerId": 7,
                "conversationId": format!("legacy-{role_str}"),
                "compactionBoundary": "0",
                "wireNames": legacy_wire,
            });
            let proj = reconcile_turn_tool_surface_with_deferred(
                eager,
                &deferred,
                &cfg,
                7,
                &format!("legacy-{role_str}"),
                0,
                Some(&legacy_baseline),
                &[],
            );
            let wire_names: HashSet<&str> = proj
                .wire_tools
                .iter()
                .filter_map(|s| s["function"]["name"].as_str())
                .collect();
            for read_tool in ["read_file", "glob", "grep_search", "list_files"] {
                assert!(wire_names.contains(read_tool), "{role:?}: {wire_names:?}");
            }
        }

        let ro_cfg = json!({"workerReadOnly": true});
        let ro_deferred = deferred_role_tool_specs(&ToolSurfaceOptions {
            role: SessionRole::TaskWorkerL2,
            config: ro_cfg.as_object().unwrap(),
            ledger_active: false,
            can_write_worker: false,
            has_git_workspace: true,
            conversation_input_allowed: false,
            has_project_workspace: true,
            mcp_tools: &[],
        });
        let ro_names: HashSet<&str> = ro_deferred
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(ro_names.contains("knowledge_search"));
        assert!(ro_names.contains("knowledge_get"));
        assert!(ro_names.contains("knowledge_list"));

        let cfg = Map::new();
        let l0 = compose_system_prompt(SessionRole::GlobalRouterL0, &cfg, None, &[]).unwrap();
        assert!(l0.contains("read-direct") && l0.contains("never blindly forward"));
        let l1 = compose_system_prompt(SessionRole::ProjectCoordinatorL1, &cfg, None, &[]).unwrap();
        assert!(l1.contains("all_roots=true"));
    }
}
