//! Goal-gap inspection, Watchdog signal/digest tracking, and owner notices.

use super::*;

pub(super) fn task_creator_grant_project_path(task: &Value) -> Option<String> {
    let raw = task.get("tools_config")?;
    let parsed_owned;
    let obj = match raw {
        Value::Object(map) => map,
        Value::String(text) => {
            parsed_owned = serde_json::from_str::<Value>(text).ok()?;
            parsed_owned.as_object()?
        }
        _ => return None,
    };
    obj.get(tofu_scheduler::contract::CREATOR_GRANT_KEY)
        .and_then(|grant| {
            grant
                .get("projectPath")
                .or_else(|| grant.get("project_path"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) async fn has_pending_queued_source_prefix(
    routes: &NativeRoutes,
    user_id: i64,
    conv_id: &str,
    prefix: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let Ok(Value::Array(rows)) = routes.query("queue.list", payload).await else {
        return false;
    };
    rows.iter().any(|row| {
        row.get("sourceMessageId")
            .and_then(Value::as_str)
            .is_some_and(|src| src.starts_with(prefix))
    })
}

pub(super) async fn record_list_all(
    routes: &NativeRoutes,
    user_id: i64,
    namespace: &str,
    prefix: &str,
) -> Vec<Value> {
    const PROTOCOL_MAX_PAGE: usize = 1000;
    let mut out = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut q = Map::new();
        q.insert("namespace".to_owned(), json!(namespace));
        q.insert("user_id".to_owned(), json!(user_id));
        if !prefix.is_empty() {
            q.insert("prefix".to_owned(), json!(prefix));
        }
        if let Some(cursor) = after_key.as_deref() {
            q.insert("after_key".to_owned(), json!(cursor));
        }
        q.insert("limit".to_owned(), json!(PROTOCOL_MAX_PAGE));
        let Ok(raw) = routes.query("record.list", q).await else {
            break;
        };
        let rows = match raw {
            Value::Array(items) => items,
            Value::Object(obj) => obj
                .get("records")
                .or_else(|| obj.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.extend(rows);
        if count < PROTOCOL_MAX_PAGE {
            break;
        }
        match last_key {
            Some(next) if after_key.as_deref() != Some(next.as_str()) => after_key = Some(next),
            _ => break,
        }
    }
    out
}

pub(super) async fn list_active_conversation_ids(
    routes: &NativeRoutes,
    user_id: i64,
) -> HashSet<String> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert(
        "task_kinds".to_owned(),
        json!(["conversation-attempt", "conversation-plan"]),
    );
    let Ok(raw) = routes.query("worker_job.active.list", payload).await else {
        return HashSet::new();
    };
    let rows = match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("jobs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut active = HashSet::new();
    for row in rows {
        if let Some(uid) = row.get("user_id").and_then(Value::as_i64) {
            if uid != user_id {
                continue;
            }
        }
        if let Some(cid) = row
            .get("conversation_id")
            .or_else(|| row.get("conversationId"))
            .or_else(|| row.get("convId"))
            .or_else(|| row.pointer("/payload/conversationId"))
            .or_else(|| row.pointer("/payload/conversation_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            active.insert(cid.to_owned());
        }
    }
    active
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaperGoalGap {
    pub(super) verdict: String,
    pub(super) blocking_gaps: Vec<String>,
    pub(super) next_actions: Vec<String>,
    pub(super) reasons: Vec<String>,
}

impl PaperGoalGap {
    pub(super) fn measured_lines(&self) -> String {
        let mut lines = Vec::new();
        if !self.blocking_gaps.is_empty() {
            lines.push(format!("blocking_gaps: {}", self.blocking_gaps.join(" | ")));
        }
        if !self.next_actions.is_empty() {
            lines.push(format!("next_actions: {}", self.next_actions.join(" | ")));
        }
        if lines.is_empty() && !self.reasons.is_empty() {
            lines.push(format!("reasons: {}", self.reasons.join(" | ")));
        }
        lines.join("; ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CodeRepoGoalGap {
    pub(super) unreviewed_completed_workers: Vec<String>,
    pub(super) unlanded_integration_refs: Vec<String>,
}

impl CodeRepoGoalGap {
    pub(super) fn measured_lines(&self) -> String {
        let mut lines = Vec::new();
        if !self.unreviewed_completed_workers.is_empty() {
            lines.push(format!(
                "unreviewed_completed_workers: {}",
                self.unreviewed_completed_workers.join(", ")
            ));
        }
        if !self.unlanded_integration_refs.is_empty() {
            lines.push(format!(
                "unlanded_integration_refs: {}",
                self.unlanded_integration_refs.join(" | ")
            ));
        }
        lines.join("; ")
    }
}

pub(super) struct ScheduledGoalGapWake {
    pub(super) project_path: String,
    pub(super) conversation_id: String,
    pub(super) wake_key: String,
    pub(super) brief: String,
}

pub(super) fn goal_gap_wake_brief(project: &ProjectBoardAttentionItem) -> String {
    if let Some(goal) = &project.goal_gap {
        let measured = goal.measured_lines();
        return format!(
            "[Paper goal gap] Project '{}' (Coordinator {}): the owner's objective is a submittable manuscript. The task board is empty or completed and no live Conversation/Worker exists, but the paper submission readiness verdict is {}.\nMeasured readiness state: {}\nAn empty or completed task board does not mean the goal is achieved. Derive and dispatch the next concrete gap task(s) with delegate_project_work and keep the task board current with update_task_progress. Treat only real technical gaps as actionable; skip work only the owner can perform.",
            project.project_path,
            project.conversation_id,
            goal.verdict,
            if measured.is_empty() {
                "no additional detail".to_owned()
            } else {
                measured
            }
        );
    }
    if let Some(code_gap) = &project.code_goal_gap {
        let measured = code_gap.measured_lines();
        return format!(
            "[Code repo goal gap] Project '{}' (Coordinator {}): the task board has no open items and no live Worker is running, yet finished work remains unreviewed or unlanded.\nMeasured repo state: {}\nInspect and review completed Workers with review_project_work(action=\"accept\", land=true) and sync or report any ahead integration refs (refs/heads/tofu/integration/*) so verified work reaches the project branch.",
            project.project_path,
            project.conversation_id,
            if measured.is_empty() {
                "pending review or integration sync".to_owned()
            } else {
                measured
            }
        );
    }
    String::new()
}

#[derive(Debug, Default, Clone)]
pub(super) struct ProjectBoardAttentionItem {
    pub(super) project_path: String,
    pub(super) conversation_id: String,
    pub(super) dangling_decision: usize,
    pub(super) orphaned_dispatch: usize,
    pub(super) ready_to_dispatch: usize,
    pub(super) unverified_in_progress: usize,
    pub(super) recheckable_external_wait: usize,
    pub(super) task_count: usize,
    pub(super) task_key_count: usize,
    pub(super) board_revision: u64,
    pub(super) goal_gap: Option<PaperGoalGap>,
    pub(super) code_goal_gap: Option<CodeRepoGoalGap>,
}

impl ProjectBoardAttentionItem {
    pub(super) fn board_actionable_count(&self) -> usize {
        self.dangling_decision
            + self.orphaned_dispatch
            + self.ready_to_dispatch
            + self.unverified_in_progress
    }

    pub(super) fn actionable_count(&self) -> usize {
        self.board_actionable_count() + usize::from(self.has_goal_gap())
    }

    pub(super) fn has_board_attention(&self) -> bool {
        self.board_actionable_count() > 0 || self.recheckable_external_wait > 0
    }

    pub(super) fn has_goal_gap(&self) -> bool {
        self.goal_gap.is_some() || self.code_goal_gap.is_some()
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct BoardRevivalAttention {
    pub(super) projects: Vec<ProjectBoardAttentionItem>,
}

impl BoardRevivalAttention {
    pub(super) fn has_attention(&self) -> bool {
        !self.projects.is_empty()
    }

    pub(super) fn actionable_count(&self) -> usize {
        self.projects
            .iter()
            .map(ProjectBoardAttentionItem::actionable_count)
            .sum()
    }

    pub(super) fn recheckable_count(&self) -> usize {
        self.projects
            .iter()
            .map(|project| project.recheckable_external_wait)
            .sum()
    }

    pub(super) fn summary_lines(&self) -> String {
        self.projects
            .iter()
            .map(|p| {
                let mut parts = Vec::new();
                if p.dangling_decision > 0 {
                    parts.push(format!("{} dangling_decision", p.dangling_decision));
                }
                if p.orphaned_dispatch > 0 {
                    parts.push(format!("{} orphaned_dispatch", p.orphaned_dispatch));
                }
                if p.ready_to_dispatch > 0 {
                    parts.push(format!("{} ready_to_dispatch", p.ready_to_dispatch));
                }
                if p.unverified_in_progress > 0 {
                    parts.push(format!(
                        "{} unverified_in_progress",
                        p.unverified_in_progress
                    ));
                }
                if p.recheckable_external_wait > 0 {
                    parts.push(format!(
                        "{} recheckable_external_wait",
                        p.recheckable_external_wait
                    ));
                }
                let mut line = format!(
                    "- {} ({}): {}",
                    p.project_path,
                    p.conversation_id,
                    parts.join(", ")
                );
                if let Some(goal) = &p.goal_gap {
                    let measured = goal.measured_lines();
                    line.push_str(&format!(
                        "\n  goal_gap verdict={} (task board empty/completed, no live work){}",
                        goal.verdict,
                        if measured.is_empty() {
                            String::new()
                        } else {
                            format!("; {measured}")
                        }
                    ));
                }
                if let Some(code_gap) = &p.code_goal_gap {
                    let measured = code_gap.measured_lines();
                    line.push_str(&format!(
                        "\n  code_goal_gap (task board empty/completed, no live work){}",
                        if measured.is_empty() {
                            String::new()
                        } else {
                            format!("; {measured}")
                        }
                    ));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Deterministic paper-goal gap from the existing tofu-paper submission
/// readiness projection. Shared by every manuscript in the project: the
/// objective is met only when ALL manuscripts are `green` with no blocking
/// gaps. `unknown` (including empty/unrecognized verdicts and green claims with
/// gaps) never passes and is aggregated with `red > amber > unknown > green`.
pub(super) fn paper_goal_gap_from_overview(
    overview: &tofu_paper::project_overview::PaperProjectOverview,
) -> Option<PaperGoalGap> {
    use tofu_paper::project_overview::{
        aggregate_submission_verdicts, effective_submission_verdict,
    };
    if !overview.is_paper_project || overview.manuscripts.is_empty() {
        return None;
    }
    let multi = overview.manuscripts.len() > 1;
    let mut verdicts: Vec<&'static str> = Vec::with_capacity(overview.manuscripts.len());
    let mut blocking_gaps: Vec<String> = Vec::new();
    let mut next_actions: Vec<String> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut unmet_any = false;
    for ms in &overview.manuscripts {
        let readiness = &ms.submission_readiness;
        let verdict = effective_submission_verdict(&readiness.verdict, &readiness.blocking_gaps);
        verdicts.push(verdict);
        if verdict == "green" {
            continue;
        }
        unmet_any = true;
        let label = ms
            .main_tex_path
            .as_deref()
            .or(ms.pdf_rel_path.as_deref())
            .unwrap_or(ms.id.as_str())
            .to_owned();
        let mut contributed = false;
        for gap in &readiness.blocking_gaps {
            let entry = if multi {
                format!("[{label}] {gap}")
            } else {
                gap.clone()
            };
            if !blocking_gaps.contains(&entry) {
                blocking_gaps.push(entry);
            }
            contributed = true;
        }
        for action in &readiness.next_actions {
            let entry = if multi {
                format!("[{label}] {action}")
            } else {
                action.clone()
            };
            if !next_actions.contains(&entry) {
                next_actions.push(entry);
            }
            contributed = true;
        }
        if multi {
            let detail = readiness.reasons.first().cloned().unwrap_or_default();
            reasons.push(format!(
                "manuscript {label}: verdict={verdict}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            ));
        } else {
            reasons.extend(readiness.reasons.iter().cloned());
        }
        if !contributed {
            // An unmet manuscript without measured gaps/actions must still be
            // named in the brief and state digest instead of vanishing.
            let entry = if multi {
                let detail = readiness
                    .reasons
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "not ready".to_owned());
                format!("[{label}] readiness verdict is {verdict}: {detail}")
            } else {
                format!("readiness verdict is {verdict}")
            };
            if !blocking_gaps.contains(&entry) {
                blocking_gaps.push(entry);
            }
        }
    }
    if !unmet_any {
        return None;
    }
    Some(PaperGoalGap {
        verdict: aggregate_submission_verdicts(verdicts).to_owned(),
        blocking_gaps,
        next_actions,
        reasons,
    })
}

/// Evaluate the owner's submittable-manuscript goal from the existing
/// deterministic tofu-paper project overview/readiness analysis (no LLM, no
/// paid API, no timeout or backoff constant).
pub(super) async fn evaluate_paper_goal_gap(project_path: &str) -> Option<PaperGoalGap> {
    let project_path = project_path.to_owned();
    let input = tofu_paper::project_overview::PaperOverviewInput {
        project_id: tofu_paper::project_overview::stable_project_id(&project_path),
        project_path: std::path::PathBuf::from(&project_path),
        project_name: std::path::Path::new(&project_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned(),
        asset_url_prefix: String::new(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 0,
    };
    let overview =
        crate::spawn_blocking(move || tofu_paper::project_overview::analyze_paper_project(&input))
            .await
            .ok()?;
    paper_goal_gap_from_overview(&overview)
}

/// Evaluate code-repo goal gaps for non-paper bound projects with an empty or
/// all-terminal board and zero live workers: detects completed unreviewed
/// worker assignments OR unlanded Layer 1 integration refs
/// (`refs/heads/tofu/integration/*` ahead of `HEAD`) so code Leads never sit
/// silently idle with finished unreviewed/unlanded work.
pub(super) async fn evaluate_code_repo_goal_gap(
    project_path: &str,
    project_assignments: &[&Value],
) -> Option<CodeRepoGoalGap> {
    let mut unreviewed: Vec<String> = project_assignments
        .iter()
        .filter(|doc| {
            doc.get("status").and_then(Value::as_str) == Some("completed")
                && doc
                    .get("review_status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
        })
        .filter_map(|doc| {
            doc.get("assignment_id")
                .or_else(|| doc.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    unreviewed.sort();
    unreviewed.dedup();

    let proj_dir = std::path::PathBuf::from(project_path);
    let unlanded_refs = if proj_dir.join(".git").exists() {
        let dir = proj_dir.clone();
        crate::spawn_blocking(move || {
            tofu_project::git_landing_engine::list_ahead_integration_refs(&dir)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| {
                    let ref_name = entry.get("integrationRef").and_then(Value::as_str)?;
                    let ahead = entry.get("aheadCount").and_then(Value::as_u64).unwrap_or(0);
                    (ahead > 0).then(|| format!("{ref_name} (+{ahead} commit(s))"))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    if unreviewed.is_empty() && unlanded_refs.is_empty() {
        None
    } else {
        Some(CodeRepoGoalGap {
            unreviewed_completed_workers: unreviewed,
            unlanded_integration_refs: unlanded_refs,
        })
    }
}

/// Inspect all owned, active (non-paused/archived), idle project task boards
/// for actionable stalled waits (`dangling_decision`, `orphaned_dispatch`,
/// `ready_to_dispatch`, `unverified_in_progress`) and unverified actionable
/// external-resource waits (`recheckable_external_wait`). For an idle bound
/// project whose board is empty or all-terminal and has no live Worker, also
/// evaluate paper submission goal gaps OR code-repo unreviewed/unlanded work.
/// Pure structural state check — zero magic timeout or polling constants
/// (Principle 5).
pub(super) async fn inspect_board_revival_attention(
    routes: &NativeRoutes,
    user_id: i64,
    router_home: &str,
    watchdog_home: &str,
    active_convs: &HashSet<String>,
) -> BoardRevivalAttention {
    let Ok(owner_u64) = u64::try_from(user_id) else {
        return BoardRevivalAttention::default();
    };
    let prefix = format!("{user_id}:");
    let (binding_rows, question_rows, assignment_rows) = tokio::join!(
        record_list_all(routes, user_id, "project.coordination.binding.v1", &prefix),
        record_list_all(
            routes,
            user_id,
            crate::routes::router::QUESTIONS_NAMESPACE,
            &prefix
        ),
        record_list_all(
            routes,
            user_id,
            tofu_contracts::worker_assignment::NAMESPACE,
            &prefix
        ),
    );
    if binding_rows.is_empty() {
        return BoardRevivalAttention::default();
    }

    let norm_router = crate::routes::normalize_project_path(router_home);
    let norm_watchdog = crate::routes::normalize_project_path(watchdog_home);

    let mut open_questions_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    for row in question_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if let Some(owner) = val.get("owner").and_then(Value::as_i64) {
            if owner != user_id {
                continue;
            }
        }
        if val.get("status").and_then(Value::as_str) != Some("open") {
            continue;
        }
        let Some(cid) = val
            .get("coordinatorId")
            .or_else(|| val.get("coordinator_id"))
            .or_else(|| val.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let entry = open_questions_by_conv.entry(cid.to_owned()).or_default();
        for field in ["guidanceId", "guidance_id", "questionId", "question_id"] {
            if let Some(id) = val
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert(id.to_owned());
            }
        }
    }

    let mut items = Vec::new();
    for row in binding_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if let Some(owner) = val
            .get("user_id")
            .or_else(|| val.get("owner"))
            .and_then(Value::as_i64)
        {
            if owner != user_id {
                continue;
            }
        }
        if val.get("availability").and_then(Value::as_str) == Some("unavailable") {
            continue;
        }
        let Some(raw_project) = val
            .get("projectPath")
            .or_else(|| val.get("project_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let project = crate::routes::normalize_project_path(raw_project);
        if project.is_empty() || project == norm_router || project == norm_watchdog {
            continue;
        }
        let Some(conv_id) = val
            .get("conversationId")
            .or_else(|| val.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if active_convs.contains(conv_id) {
            continue;
        }
        if matches!(
            admits_new_project_work(routes, user_id, &project).await,
            Ok(false)
        ) {
            continue;
        }

        let project_assignments: Vec<&Value> = assignment_rows
            .iter()
            .filter_map(|r| r.get("value").filter(|v| v.is_object()))
            .filter(|doc| {
                let doc_proj = doc
                    .get("project_path")
                    .or_else(|| doc.get("projectPath"))
                    .and_then(Value::as_str)
                    .map(crate::routes::normalize_project_path)
                    .unwrap_or_default();
                let parent = doc
                    .get("parent_conversation_id")
                    .or_else(|| doc.get("parentConversationId"))
                    .and_then(Value::as_str);
                doc_proj == project || parent == Some(conv_id)
            })
            .collect();

        let head_key = tofu_turn_lifecycle::task_history::progress_head_key(owner_u64, &project);
        let mut q = Map::new();
        q.insert(
            "namespace".to_owned(),
            Value::String("project.coordinator.progress.v1".to_owned()),
        );
        q.insert("user_id".to_owned(), Value::from(user_id));
        q.insert("key".to_owned(), Value::String(head_key));
        let Ok(head_rec) = routes.query("record.get", q).await else {
            continue;
        };
        let empty_tasks: Vec<Value> = Vec::new();
        let board_val = head_rec
            .pointer("/value/board")
            .filter(|v| v.is_object())
            .unwrap_or(&Value::Null);
        let tasks = board_val
            .get("tasks")
            .and_then(Value::as_array)
            .unwrap_or(&empty_tasks);
        let task_keys: Vec<String> = head_rec
            .pointer("/value/taskKeys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let task_key_count = task_keys.len();
        let board_revision = board_val
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let has_open_tasks = tasks.iter().any(|t| {
            matches!(
                t.get("status").and_then(Value::as_str),
                Some("pending" | "in_progress")
            )
        });
        if !has_open_tasks {
            // Clearing or completing the task board never proves the owner's
            // objective is met. For an idle bound project with no live Worker
            // and no open board row (including owner-only waits, which stay
            // pending), evaluate paper submission readiness OR code-repo
            // unreviewed/unlanded work so Leads never sit silently idle.
            match crate::routes::projects::load_live_assignment_ids_for_project(
                routes, user_id, &project, conv_id,
            )
            .await
            {
                Ok(ids) if ids.is_empty() => {}
                // Live Worker or transient storage failure: never wake.
                _ => continue,
            }
            if let Some(goal_gap) = evaluate_paper_goal_gap(&project).await {
                items.push(ProjectBoardAttentionItem {
                    project_path: project,
                    conversation_id: conv_id.to_owned(),
                    dangling_decision: 0,
                    orphaned_dispatch: 0,
                    ready_to_dispatch: 0,
                    unverified_in_progress: 0,
                    recheckable_external_wait: 0,
                    task_count: tasks.len(),
                    task_key_count,
                    board_revision,
                    goal_gap: Some(goal_gap),
                    code_goal_gap: None,
                });
            } else if let Some(code_goal_gap) =
                evaluate_code_repo_goal_gap(&project, &project_assignments).await
            {
                items.push(ProjectBoardAttentionItem {
                    project_path: project,
                    conversation_id: conv_id.to_owned(),
                    dangling_decision: 0,
                    orphaned_dispatch: 0,
                    ready_to_dispatch: 0,
                    unverified_in_progress: 0,
                    recheckable_external_wait: 0,
                    task_count: tasks.len(),
                    task_key_count,
                    board_revision,
                    goal_gap: None,
                    code_goal_gap: Some(code_goal_gap),
                });
            }
            continue;
        }

        let needs_live_probe = tasks.iter().any(|t| {
            let st = t.get("status").and_then(Value::as_str);
            st == Some("in_progress")
                || (st == Some("pending")
                    && matches!(
                        t.pointer("/blocker/kind").and_then(Value::as_str),
                        Some("active_dispatch" | "blocked_by_dependency")
                    ))
        });
        let live_assignments = if needs_live_probe {
            match crate::routes::projects::load_live_assignment_ids_for_project(
                routes, user_id, &project, conv_id,
            )
            .await
            {
                Ok(ids) => ids,
                // Fail closed on transient storage errors so we never misclassify live workers.
                Err(_) => continue,
            }
        } else {
            HashSet::new()
        };

        let mut dependency_phases: HashMap<String, String> = HashMap::new();
        for doc in &project_assignments {
            let Some(aid) = doc
                .get("assignment_id")
                .or_else(|| doc.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let phase = if live_assignments.contains(aid) {
                "active"
            } else {
                match doc.get("status").and_then(Value::as_str).unwrap_or("") {
                    "completed" => {
                        if doc.get("landed").and_then(Value::as_bool) == Some(true)
                            || doc.get("review_status").and_then(Value::as_str) == Some("accepted")
                        {
                            "delivered"
                        } else {
                            "awaiting_review"
                        }
                    }
                    "running" | "pending" => "orphaned",
                    _ => "ended",
                }
            };
            dependency_phases.insert(aid.to_owned(), phase.to_owned());
        }

        let empty_q = HashSet::new();
        let active_q = open_questions_by_conv.get(conv_id).unwrap_or(&empty_q);
        let padded_keys: Vec<String> = if task_keys.len() == tasks.len() {
            task_keys
        } else {
            (0..tasks.len()).map(|i| format!("row-{i}")).collect()
        };
        let evidence_rows =
            tofu_turn_lifecycle::progress::build_board_evidence_rows_with_dependencies(
                board_val,
                &padded_keys,
                &live_assignments,
                active_q,
                Some(&dependency_phases),
            );
        let diag = tofu_turn_lifecycle::progress::summarize_wait_diagnostics(
            tasks,
            Some(&evidence_rows),
            Some(active_q),
            Some(&live_assignments),
            Some(&dependency_phases),
        );
        // Only treat unverified_in_progress as actionable when zero live workers exist.
        let actionable_unverified = if live_assignments.is_empty() {
            diag.unverified_in_progress
        } else {
            0
        };
        if diag.dangling_decision > 0
            || diag.orphaned_dispatch > 0
            || diag.ready_to_dispatch > 0
            || actionable_unverified > 0
            || diag.external_resource > 0
        {
            items.push(ProjectBoardAttentionItem {
                project_path: project,
                conversation_id: conv_id.to_owned(),
                dangling_decision: diag.dangling_decision,
                orphaned_dispatch: diag.orphaned_dispatch,
                ready_to_dispatch: diag.ready_to_dispatch,
                unverified_in_progress: actionable_unverified,
                recheckable_external_wait: diag.external_resource,
                task_count: tasks.len(),
                task_key_count,
                board_revision,
                goal_gap: None,
                code_goal_gap: None,
            });
        }
    }

    items.sort_by(|a, b| a.project_path.cmp(&b.project_path));
    BoardRevivalAttention { projects: items }
}

pub(super) struct OpenWatchdogSignals {
    pub(super) total: usize,
    pub(super) newest_seen_ms: u64,
    pub(super) entries: Vec<(String, u64)>,
}

pub(super) fn parse_signal_timestamp_ms(value: Option<&Value>) -> Option<u64> {
    let val = value?;
    if let Some(n) = val.as_u64() {
        return if n == 0 {
            None
        } else if n < 1_000_000_000_000 {
            Some(n.saturating_mul(1000))
        } else {
            Some(n)
        };
    }
    if let Some(f) = val.as_f64() {
        if f > 0.0 && f.is_finite() {
            return Some(if f < 1_000_000_000_000.0 {
                (f * 1000.0) as u64
            } else {
                f as u64
            });
        }
    }
    val.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
        .and_then(|dt| u64::try_from(dt.timestamp_millis()).ok())
}

pub(super) fn watchdog_signal_seen_ms(val: &Map<String, Value>) -> u64 {
    parse_signal_timestamp_ms(val.get("last_seen_ms"))
        .or_else(|| parse_signal_timestamp_ms(val.get("updatedAtMs")))
        .or_else(|| parse_signal_timestamp_ms(val.get("createdAtMs")))
        .or_else(|| parse_signal_timestamp_ms(val.get("last_seen_at")))
        .or_else(|| parse_signal_timestamp_ms(val.get("updated_at")))
        .or_else(|| parse_signal_timestamp_ms(val.get("created_at")))
        .unwrap_or(0)
}

pub(super) async fn inspect_open_watchdog_signals(
    routes: &NativeRoutes,
    user_id: i64,
) -> OpenWatchdogSignals {
    let open_prefix = format!("{user_id}:");
    let (live_rows, open_rows) = tokio::join!(
        record_list_all(routes, user_id, "watchdog.signals.v1", "sig:"),
        record_list_all(routes, user_id, "router.watchdog.open.v1", &open_prefix),
    );
    let mut seen = std::collections::HashSet::new();
    let mut newest_seen_ms = 0u64;
    let mut entries: Vec<(String, u64)> = Vec::new();
    for row in live_rows {
        if let Some(val) = row.get("value").and_then(Value::as_object) {
            if val.get("status").and_then(Value::as_str) == Some("open") {
                let sig_conv = val
                    .get("conversation_id")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if crate::routes::router::is_ephemeral_probe_conv_id(sig_conv) {
                    continue;
                }
                if let Some(id) = val
                    .get("id")
                    .or_else(|| val.get("signalId"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                {
                    if seen.insert(id.to_owned()) {
                        let seen_ms = watchdog_signal_seen_ms(val);
                        newest_seen_ms = newest_seen_ms.max(seen_ms);
                        entries.push((id.to_owned(), seen_ms));
                    }
                }
            }
        }
    }
    for row in open_rows {
        if let Some(val) = row.get("value").and_then(Value::as_object) {
            let owner_ok = val
                .get("owner")
                .and_then(Value::as_i64)
                .is_none_or(|o| o == user_id);
            if owner_ok && val.get("status").and_then(Value::as_str) != Some("resolved") {
                let sig_conv = val
                    .get("conversationId")
                    .or_else(|| val.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if crate::routes::router::is_ephemeral_probe_conv_id(sig_conv) {
                    continue;
                }
                if let Some(id) = val
                    .get("signalId")
                    .or_else(|| val.get("id"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                {
                    if seen.insert(id.to_owned()) {
                        let seen_ms = watchdog_signal_seen_ms(val);
                        newest_seen_ms = newest_seen_ms.max(seen_ms);
                        entries.push((id.to_owned(), seen_ms));
                    }
                }
            }
        }
    }
    entries.sort();
    OpenWatchdogSignals {
        total: entries.len(),
        newest_seen_ms,
        entries,
    }
}

pub(super) async fn read_watchdog_last_review_ms(routes: &NativeRoutes, user_id: i64) -> u64 {
    let mut q = Map::new();
    q.insert(
        "namespace".to_owned(),
        Value::String("watchdog.meta.v1".to_owned()),
    );
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert(
        "key".to_owned(),
        Value::String(format!("{user_id}:last_review")),
    );
    routes
        .query("record.get", q)
        .await
        .ok()
        .and_then(|rec| {
            let val = rec.get("value")?;
            parse_signal_timestamp_ms(val.get("reviewed_at_ms"))
                .or_else(|| parse_signal_timestamp_ms(val.get("reviewed_at")))
        })
        .unwrap_or(0)
}

/// Deterministic fingerprint of the periodic Watchdog review input state:
/// board attention counts + board revision per idle project, plus the open
/// fault signal set and its seen timestamps. No wall-clock or watermark inputs:
/// unchanged state hashes identically until a real board/signal change lands.
pub(super) fn watchdog_review_state_digest(
    attention: &BoardRevivalAttention,
    signals: &OpenWatchdogSignals,
) -> String {
    let mut projects: Vec<&ProjectBoardAttentionItem> = attention.projects.iter().collect();
    projects.sort_by(|a, b| {
        a.project_path
            .cmp(&b.project_path)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let project_state: Vec<Value> = projects
        .into_iter()
        .map(|p| {
            let (task_count, task_key_count, board_revision) = if p.has_goal_gap() {
                // Goal-gap dedupe keys only the measured objective state,
                // never completed-board prose/revision churn: the Coordinator
                // may tidy a completed board after a wake without that alone
                // re-waking it.
                (0, 0, 0)
            } else {
                (p.task_count, p.task_key_count, p.board_revision)
            };
            let mut entry = json!({
                "projectPath": p.project_path,
                "conversationId": p.conversation_id,
                "actionable": p.actionable_count(),
                "recheckable": p.recheckable_external_wait,
                "danglingDecision": p.dangling_decision,
                "orphanedDispatch": p.orphaned_dispatch,
                "readyToDispatch": p.ready_to_dispatch,
                "recheckableExternalWait": p.recheckable_external_wait,
                "taskCount": task_count,
                "taskKeyCount": task_key_count,
                "boardRevision": board_revision,
            });
            if p.unverified_in_progress > 0 {
                entry["unverifiedInProgress"] = json!(p.unverified_in_progress);
            }
            if let Some(goal) = &p.goal_gap {
                entry["goalGap"] = json!({
                    "verdict": goal.verdict,
                    "blockingGaps": goal.blocking_gaps,
                    "nextActions": goal.next_actions,
                    "reasons": goal.reasons,
                });
            }
            if let Some(code_gap) = &p.code_goal_gap {
                entry["codeGoalGap"] = json!({
                    "unreviewedCompletedWorkers": code_gap.unreviewed_completed_workers,
                    "unlandedIntegrationRefs": code_gap.unlanded_integration_refs,
                });
            }
            entry
        })
        .collect();
    let mut signal_entries = signals.entries.clone();
    signal_entries.sort();
    let signal_state: Vec<Value> = signal_entries
        .iter()
        .map(|(id, seen_ms)| json!([id, seen_ms]))
        .collect();
    sorted_json_sha256_hex(&json!({
        "projects": project_state,
        "signalCount": signals.total,
        "signalNewestSeenMs": signals.newest_seen_ms,
        "signals": signal_state,
    }))
}

pub(super) async fn read_watchdog_review_state_digest(
    routes: &NativeRoutes,
    user_id: i64,
) -> Option<String> {
    let mut q = Map::new();
    q.insert(
        "namespace".to_owned(),
        Value::String("watchdog.meta.v1".to_owned()),
    );
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert(
        "key".to_owned(),
        Value::String(format!("{user_id}:review_state")),
    );
    routes.query("record.get", q).await.ok().and_then(|rec| {
        rec.get("value")
            .and_then(|v| v.get("fingerprint"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn record_watchdog_review_state(
    routes: &NativeRoutes,
    user_id: i64,
    digest: &str,
    actionable: usize,
    recheckable: usize,
    now_iso: &str,
    now_unix_ms: i64,
) {
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String("watchdog.meta.v1".to_owned()),
    );
    put_payload.insert(
        "key".to_owned(),
        Value::String(format!("{user_id}:review_state")),
    );
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "owner": user_id,
            "fingerprint": digest,
            "actionable": actionable,
            "recheckable": recheckable,
            "observedAt": now_iso,
            "observedAtMs": now_unix_ms,
        }),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "watchdog.review_state",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        eprintln!(
            "tofu-front-host: watchdog review state persistence failed: {}",
            err.message
        );
    }
}

/// Stable owner-scoped namespace for Watchdog owner notices, keyed by
/// `{user_id}:{dedupe_key}` so one digest notifies the owner at most once.
pub(super) const WATCHDOG_NOTICE_NAMESPACE: &str = "watchdog.notices.v1";

pub(super) fn watchdog_owner_dedupe_key(review_digest: &str) -> String {
    format!("watchdog-action:{review_digest}")
}

/// Per-project structured Watchdog action fields: existing board-review fields
/// plus deterministic severity/action kind/target/dedupe key (no clock input).
pub(super) fn watchdog_action_fields(
    project: &ProjectBoardAttentionItem,
    review_digest: &str,
    user_id: i64,
) -> Map<String, Value> {
    let actionable = project.actionable_count();
    let recheckable = project.recheckable_external_wait;
    let (severity, action_kind) = if project.board_actionable_count() > 0 {
        ("attention", "board_revival")
    } else if project.has_goal_gap() {
        ("attention", "goal_gap")
    } else {
        ("info", "external_recheck")
    };
    let mut fields = Map::new();
    fields.insert("owner".into(), json!(user_id));
    fields.insert("projectPath".into(), json!(project.project_path));
    fields.insert("conversationId".into(), json!(project.conversation_id));
    fields.insert("actionable".into(), json!(actionable));
    fields.insert("recheckable".into(), json!(recheckable));
    fields.insert("revivable".into(), json!(actionable + recheckable));
    fields.insert("danglingDecision".into(), json!(project.dangling_decision));
    fields.insert("orphanedDispatch".into(), json!(project.orphaned_dispatch));
    fields.insert("readyToDispatch".into(), json!(project.ready_to_dispatch));
    fields.insert(
        "recheckableExternalWait".into(),
        json!(project.recheckable_external_wait),
    );
    fields.insert("taskCount".into(), json!(project.task_count));
    fields.insert("taskKeyCount".into(), json!(project.task_key_count));
    fields.insert("boardRevision".into(), json!(project.board_revision));
    fields.insert("severity".into(), json!(severity));
    fields.insert("action_kind".into(), json!(action_kind));
    fields.insert(
        "owner_action_target".into(),
        json!(format!(
            "{}#{}",
            project.project_path, project.conversation_id
        )),
    );
    fields.insert(
        "dedupe_key".into(),
        json!(watchdog_owner_dedupe_key(review_digest)),
    );
    if let Some(goal) = &project.goal_gap {
        fields.insert("goalVerdict".into(), json!(goal.verdict));
        fields.insert("goalBlockingGaps".into(), json!(goal.blocking_gaps));
        fields.insert("goalNextActions".into(), json!(goal.next_actions));
    }
    if let Some(code_gap) = &project.code_goal_gap {
        fields.insert(
            "codeUnreviewedWorkers".into(),
            json!(code_gap.unreviewed_completed_workers),
        );
        fields.insert(
            "codeUnlandedIntegrationRefs".into(),
            json!(code_gap.unlanded_integration_refs),
        );
    }
    fields
}

/// Deterministic owner notice payload derived from the first actionable board
/// (or first board for info-only notices); order-independent over projects.
pub(super) fn watchdog_owner_notice_payload(
    projects: &[ProjectBoardAttentionItem],
    review_digest: &str,
    user_id: i64,
    open_signals: usize,
    now_iso: &str,
    now_unix_ms: i64,
) -> Map<String, Value> {
    let mut ordered: Vec<&ProjectBoardAttentionItem> = projects.iter().collect();
    ordered.sort_by(|a, b| {
        a.project_path
            .cmp(&b.project_path)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let primary = ordered
        .iter()
        .find(|p| p.actionable_count() > 0)
        .or_else(|| ordered.first())
        .copied();
    let actionable_total: usize = projects
        .iter()
        .map(ProjectBoardAttentionItem::actionable_count)
        .sum();
    let recheckable_total: usize = projects.iter().map(|p| p.recheckable_external_wait).sum();
    let notice = primary.map_or_else(
        || {
            let mut f = Map::new();
            f.insert("owner".into(), json!(user_id));
            f.insert("severity".into(), json!("info"));
            f.insert("action_kind".into(), json!("external_recheck"));
            f.insert("owner_action_target".into(), Value::Null);
            f.insert(
                "dedupe_key".into(),
                json!(watchdog_owner_dedupe_key(review_digest)),
            );
            f
        },
        |p| watchdog_action_fields(p, review_digest, user_id),
    );
    let mut payload = Map::new();
    payload.insert("owner".into(), json!(user_id));
    payload.insert("kind".into(), json!("watchdog.owner_notice"));
    payload.insert("seen".into(), Value::Bool(false));
    payload.insert("observedAt".into(), json!(now_iso));
    payload.insert("observedAtMs".into(), json!(now_unix_ms));
    payload.insert("actionable".into(), json!(actionable_total));
    payload.insert("recheckable".into(), json!(recheckable_total));
    payload.insert("openSignals".into(), json!(open_signals));
    payload.insert("stateDigest".into(), json!(review_digest));
    for (k, v) in notice {
        payload.insert(k, v);
    }
    payload
}

/// Write the owner notice once per dedupe key via the existing owner-scoped
/// `record.put` API; an existing record for the same key is a silent no-op.
#[allow(clippy::too_many_arguments)]
pub(super) async fn record_watchdog_owner_notice(
    routes: &NativeRoutes,
    user_id: i64,
    review_digest: &str,
    projects: &[ProjectBoardAttentionItem],
    open_signals: usize,
    now_iso: &str,
    now_unix_ms: i64,
) {
    let dedupe_key = watchdog_owner_dedupe_key(review_digest);
    let key = format!("{user_id}:{dedupe_key}");
    let mut q = Map::new();
    q.insert(
        "namespace".to_owned(),
        Value::String(WATCHDOG_NOTICE_NAMESPACE.to_owned()),
    );
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert("key".to_owned(), Value::String(key.clone()));
    let already_recorded = routes
        .query("record.get", q)
        .await
        .ok()
        .is_some_and(|rec| rec.get("value").is_some_and(|v| !v.is_null()));
    if already_recorded {
        return;
    }
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(WATCHDOG_NOTICE_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        Value::Object(watchdog_owner_notice_payload(
            projects,
            review_digest,
            user_id,
            open_signals,
            now_iso,
            now_unix_ms,
        )),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "watchdog.owner_notice",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        eprintln!(
            "tofu-front-host: watchdog owner notice persistence failed: {}",
            err.message
        );
    }
}

/// Ensure a durable `router.owner.attention.v1` record exists whenever
/// `watchdog_state_unchanged` suppresses a review while an actively stuck
/// board (`actionable_count() > 0`) remains unchanged across reviews, so the
/// stall is visible in Owner Attention Center instead of being silently
/// swallowed. Idempotent per `(user_id, review_digest)` and never triggers
/// duplicate Watchdog wakes or `watchdog.notices.v1` rows.
pub(super) async fn ensure_stalled_board_owner_attention(
    routes: &NativeRoutes,
    user_id: i64,
    review_digest: &str,
    projects: &[ProjectBoardAttentionItem],
    now_iso: &str,
    now_unix_ms: i64,
) {
    let stuck: Vec<&ProjectBoardAttentionItem> = projects
        .iter()
        .filter(|p| p.actionable_count() > 0)
        .collect();
    if stuck.is_empty() {
        return;
    }
    let ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    let attn_id = format!(
        "wd-stalled-{}",
        &review_digest[..review_digest.len().min(20)]
    );
    let key = format!("{user_id}:{attn_id}");
    let mut q = Map::new();
    q.insert("namespace".to_owned(), Value::String(ns.to_owned()));
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert("key".to_owned(), Value::String(key.clone()));
    if routes
        .query("record.get", q)
        .await
        .ok()
        .is_some_and(|rec| rec.get("value").is_some_and(Value::is_object))
    {
        return;
    }
    let primary = stuck[0];
    let tasks: Vec<Value> = stuck
        .iter()
        .map(|p| {
            json!({
                "title": format!(
                    "{} (ready={}, orphaned={}, dangling={}, unverified={})",
                    p.project_path,
                    p.ready_to_dispatch,
                    p.orphaned_dispatch,
                    p.dangling_decision,
                    p.unverified_in_progress
                ),
                "projectPath": p.project_path,
                "coordinatorId": p.conversation_id,
                "boardRevision": p.board_revision,
            })
        })
        .collect();
    let total_actionable: usize = stuck.iter().map(|p| p.actionable_count()).sum();
    let mut put_payload = Map::new();
    put_payload.insert("namespace".to_owned(), Value::String(ns.to_owned()));
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "id": attn_id,
            "owner": user_id,
            "kind": "coordinator_board_stalled",
            "namespace": ns,
            "projectPath": primary.project_path,
            "coordinatorId": primary.conversation_id,
            "boardRevision": primary.board_revision,
            "stateDigest": review_digest,
            "actionable": total_actionable,
            "terminalTaskCount": total_actionable,
            "tasks": tasks,
            "status": "open",
            "createdAt": now_iso,
            "createdAtMs": now_unix_ms,
        }),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "watchdog.stalled_owner_attention",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        eprintln!(
            "[project_dispatch] failed persisting stalled_owner_attention user={user_id}: {err}"
        );
    }
}

pub(super) async fn count_active_portfolio_opportunities(
    routes: &NativeRoutes,
    user_id: i64,
) -> usize {
    let prefix = format!("{user_id}:");
    let rows = record_list_all(routes, user_id, "router.portfolio.opportunity.v1", &prefix).await;
    if rows.is_empty() {
        return 0;
    }
    rows.iter()
        .filter(|row| {
            row.get("value")
                .and_then(Value::as_object)
                .and_then(|val| val.get("state").and_then(Value::as_str))
                .is_some_and(|state| {
                    !matches!(
                        state,
                        "closed" | "completed" | "cancelled" | "killed" | "expired"
                    )
                })
        })
        .count()
}
