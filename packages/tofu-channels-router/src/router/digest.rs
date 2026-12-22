//! Deterministic daily digest assembly and formatting.
//!
//! Ported from `packages/tofu-channels-router/src/router`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::channels::model::channel_trait_str;
use crate::channels::render::{render_report_for_channel, RenderedMessage};
use crate::channels::reporting::{
    sanitize_owner_copy, CostOverview, DigestHealth, DigestItem, ProgressActivity,
    ProgressEmission, ReportDeduplicator, ReportEnvelope,
};
use crate::error::RpcError;
use crate::router::digest_messages::{copy_str, messages_for, normalize_language};
use crate::router::watchdog::{fault_kind_display_title, parse_fault_signal};
use crate::util::{
    format_iso_ymd_hm, format_template, local_mmdd_hhmm, py_int_or_zero, py_str_or_empty,
};

pub fn project_name(path: Option<&Value>) -> String {
    let raw = py_str_or_empty(path);
    let trimmed = raw.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

pub fn stamp(milliseconds: Option<&Value>) -> String {
    let ms = match milliseconds {
        None | Some(Value::Null) => return "\u{2014}".to_string(),
        Some(Value::Bool(false)) => return "\u{2014}".to_string(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    return "\u{2014}".to_string();
                }
                i
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 || !f.is_finite() {
                    return "\u{2014}".to_string();
                }
                f as i64
            } else {
                return "\u{2014}".to_string();
            }
        }
        Some(Value::String(s)) => {
            if s.is_empty() {
                return "\u{2014}".to_string();
            }
            match s.parse::<i64>() {
                Ok(0) | Err(_) => return "\u{2014}".to_string(),
                Ok(v) => v,
            }
        }
        _ => return "\u{2014}".to_string(),
    };
    local_mmdd_hhmm(ms)
}

pub fn window_since(value: Option<&Value>) -> String {
    let raw = match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    };
    format_iso_ymd_hm(&raw)
}

pub fn fault_section(
    signals: &[Value],
    copy: &Map<String, Value>,
    titles: &Map<String, Value>,
) -> Option<String> {
    struct Group {
        count: usize,
        subjects: BTreeMap<(String, String), usize>,
        first: i64,
        projects: BTreeSet<String>,
    }

    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let mut accepted_signals = 0usize;
    for signal in signals {
        let Some(parsed) = parse_fault_signal(signal) else {
            continue;
        };
        accepted_signals += 1;
        let kind = if !parsed.semantic_kind.is_empty() {
            parsed.semantic_kind
        } else {
            parsed.raw_kind
        };
        let conversation = parsed.conversation_id;
        let role = parsed.role;
        let project = parsed.project_path;
        let created = parsed.last_seen_ms;

        let group = groups.entry(kind).or_insert_with(|| Group {
            count: 0,
            subjects: BTreeMap::new(),
            first: created,
            projects: BTreeSet::new(),
        });
        group.count += 1;
        *group
            .subjects
            .entry((conversation, role.clone()))
            .or_insert(0) += 1;
        if created != 0 && (group.first == 0 || created < group.first) {
            group.first = created;
        }
        if !project.is_empty() && role != "global_router" && role != "watchdog" {
            let trimmed = project.trim_end_matches('/');
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
            group.projects.insert(name);
        }
    }
    if groups.is_empty() {
        return None;
    }

    let count_str = accepted_signals.to_string();
    let mut lines = vec![format_template(
        copy_str(copy, "faults_title"),
        &[("count", &count_str)],
    )];

    let mut entries: Vec<(String, Group)> = groups.into_iter().collect();
    entries.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(&b.0)));

    let sep = copy_str(copy, "list_separator");
    for (kind, group) in entries {
        let title_key = format!("err.k.{kind}.title");
        let title = titles
            .get(&title_key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                format_template(copy_str(copy, "unknown_fault"), &[("kind", &kind)])
            });
        let gcount = group.count.to_string();
        lines.push(format_template(
            copy_str(copy, "fault_group"),
            &[("title", &title), ("count", &gcount)],
        ));

        let mut subj_entries: Vec<((String, String), usize)> = group.subjects.into_iter().collect();
        subj_entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut formatted_subjects = Vec::with_capacity(subj_entries.len());
        for ((conversation, role), cnt) in subj_entries {
            let label = if role.is_empty() {
                copy_str(copy, "role_task")
            } else {
                let role_key = format!("role_{role}");
                copy.get(&role_key)
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| copy_str(copy, "role_task"))
            };
            let conv_display = if conversation.is_empty() {
                copy_str(copy, "unknown_subject")
            } else {
                conversation.as_str()
            };
            let cnt_str = cnt.to_string();
            formatted_subjects.push(format_template(
                copy_str(copy, "fault_conversation"),
                &[
                    ("conversation", conv_display),
                    ("role", label),
                    ("count", &cnt_str),
                ],
            ));
        }
        let subjects_joined = formatted_subjects.join(sep);
        let first_val = Value::from(group.first);
        let first_str = stamp(Some(&first_val));
        lines.push(format_template(
            copy_str(copy, "fault_subjects"),
            &[("subjects", &subjects_joined), ("first", &first_str)],
        ));

        if !group.projects.is_empty() {
            let projects_joined: String = group.projects.into_iter().collect::<Vec<_>>().join(sep);
            lines.push(format_template(
                copy_str(copy, "fault_projects"),
                &[("projects", &projects_joined)],
            ));
        }
    }

    Some(lines.join("\n"))
}

pub fn select_deliveries(projects: &[Value]) -> Vec<Value> {
    let mut deliveries = Vec::new();
    for entry in projects {
        let Some(last_report) = entry.get("last_report").and_then(Value::as_object) else {
            continue;
        };
        let is_delivery = last_report.get("kind").and_then(Value::as_str) == Some("delivery");
        let is_unread = last_report
            .get("unread")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                Value::String(s) => !s.is_empty(),
                _ => false,
            })
            .unwrap_or(false);
        if is_delivery && is_unread {
            deliveries.push(json!({
                "title": last_report.get("title").cloned().unwrap_or(Value::Null),
                "project": entry.get("project_path").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    deliveries
}

pub fn select_silent(projects: &[Value]) -> Vec<String> {
    let mut silent = Vec::new();
    for entry in projects {
        let active = entry
            .get("active_workers")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0);
        let has_report = match entry.get("last_report") {
            None | Some(Value::Null) => false,
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        };
        if active > 0 && !has_report {
            silent.push(project_name(entry.get("project_path")));
        }
    }
    silent
}

fn render_digest_body(payload: &Value) -> Value {
    let lang = normalize_language(payload.get("language").and_then(Value::as_str));
    let copy = messages_for(Some(lang));
    let now_ms = py_int_or_zero(payload.get("now_ms"));
    let stamp_str = payload.get("stamp").and_then(Value::as_str).unwrap_or("");
    let date_str = payload.get("date").and_then(Value::as_str).unwrap_or("");
    let previous = payload.get("previous_run").filter(|v| match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Bool(b) => *b,
        _ => true,
    });

    let questions = payload
        .get("questions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let overdue = payload
        .get("overdue")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let faults = payload
        .get("faults")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let fault_section_override = payload.get("fault_section").and_then(Value::as_str);
    let titles = payload.get("error_titles").and_then(Value::as_object);
    let deliveries = payload
        .get("deliveries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let silent = payload
        .get("silent")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let portfolio_section = payload
        .get("portfolio_section")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let portfolio_counts = payload.get("portfolio_counts").and_then(Value::as_object);
    let memory_graduations = payload
        .get("memory_graduations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut sections: Vec<String> = Vec::new();

    // 1. Open decisions (blocking first, then non-blocking).
    if !questions.is_empty() {
        let mut ordered: Vec<&Value> = Vec::with_capacity(questions.len());
        for q in questions {
            if q.get("blocking").and_then(Value::as_bool).unwrap_or(false) {
                ordered.push(q);
            }
        }
        for q in questions {
            if !q.get("blocking").and_then(Value::as_bool).unwrap_or(false) {
                ordered.push(q);
            }
        }
        let qcount = questions.len().to_string();
        let mut lines = vec![format_template(
            copy_str(copy, "questions_title"),
            &[("count", &qcount)],
        )];
        for q in ordered {
            let created = py_int_or_zero(q.get("createdAt"));
            // Python `int((now_ms - created) / 3_600_000)` truncates toward zero.
            let age_h = (now_ms - created) / 3_600_000;
            let age = if age_h < 48 {
                let c = age_h.max(0).to_string();
                format_template(copy_str(copy, "age_hours"), &[("count", &c)])
            } else {
                let c = age_h.div_euclid(24).to_string();
                format_template(copy_str(copy, "age_days"), &[("count", &c)])
            };
            let marker = if q.get("blocking").and_then(Value::as_bool).unwrap_or(false) {
                "⏸ "
            } else {
                ""
            };
            let qtext = py_str_or_empty(q.get("question"));
            lines.push(format_template(
                copy_str(copy, "question_line"),
                &[("marker", marker), ("question", &qtext), ("age", &age)],
            ));
            let coord = py_str_or_empty(q.get("coordinatorId"));
            if !coord.is_empty() {
                lines.push(format_template(
                    copy_str(copy, "question_source"),
                    &[("conversation", &coord)],
                ));
            }
            let def = py_str_or_empty(q.get("default"));
            if !def.is_empty() {
                lines.push(format_template(
                    copy_str(copy, "question_default"),
                    &[("default", &def)],
                ));
            }
        }
        sections.push(lines.join("\n"));
    }

    // 2. Overdue commitments.
    if !overdue.is_empty() {
        let ocount = overdue.len().to_string();
        let mut lines = vec![format_template(
            copy_str(copy, "overdue_title"),
            &[("count", &ocount)],
        )];
        for item in overdue {
            let proj_raw = py_str_or_empty(item.get("project"));
            let project = if proj_raw.is_empty() {
                String::new()
            } else {
                let pname = project_name(item.get("project"));
                format_template(copy_str(copy, "project_suffix"), &[("project", &pname)])
            };
            let slips_n = py_int_or_zero(item.get("slips"));
            let slips = if slips_n != 0 {
                let sc = slips_n.to_string();
                format_template(copy_str(copy, "commitment_slips"), &[("count", &sc)])
            } else {
                String::new()
            };
            let title = py_str_or_empty(item.get("title"));
            let due = stamp(item.get("dueAt"));
            lines.push(format_template(
                copy_str(copy, "commitment_line"),
                &[
                    ("title", &title),
                    ("project", &project),
                    ("due", &due),
                    ("slips", &slips),
                ],
            ));
        }
        sections.push(lines.join("\n"));
    }

    // 3. Open faults.
    if let Some(over) = fault_section_override {
        if !over.is_empty() {
            sections.push(over.to_string());
        }
    } else if !faults.is_empty() {
        let empty_titles = Map::new();
        if let Some(sec) = fault_section(faults, copy, titles.unwrap_or(&empty_titles)) {
            sections.push(sec);
        }
    }

    // 4. Verified deliveries.
    if !deliveries.is_empty() {
        let dcount = deliveries.len().to_string();
        let mut lines = vec![format_template(
            copy_str(copy, "deliveries_title"),
            &[("count", &dcount)],
        )];
        for item in deliveries {
            let proj_raw = py_str_or_empty(item.get("project"));
            let project = if proj_raw.is_empty() {
                String::new()
            } else {
                let pname = project_name(item.get("project"));
                format_template(copy_str(copy, "project_suffix"), &[("project", &pname)])
            };
            let title = py_str_or_empty(item.get("title"));
            lines.push(format_template(
                copy_str(copy, "delivery_line"),
                &[("title", &title), ("project", &project)],
            ));
        }
        sections.push(lines.join("\n"));
    }

    // 5. Active but silent projects.
    if !silent.is_empty() {
        let sep = copy_str(copy, "list_separator");
        let joined = silent
            .iter()
            .map(|v| v.as_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join(sep);
        sections.push(format_template(
            copy_str(copy, "silent_title"),
            &[("projects", &joined)],
        ));
    }

    // 6. Portfolio section.
    if let Some(psec) = portfolio_section {
        sections.push(psec.to_string());
    }

    // 7. Recurring ≥3× memories ready to graduate into Skills / durable rules.
    if !memory_graduations.is_empty() {
        let mut lines = Vec::new();
        for item in memory_graduations {
            let name = sanitize_owner_copy(
                item.get("name")
                    .or_else(|| item.get("title"))
                    .or_else(|| item.get("summary"))
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            if name.is_empty() {
                continue;
            }
            let rec = item
                .get("recurrence_count")
                .or_else(|| item.get("recurrenceCount"))
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .to_string();
            lines.push(format_template(
                copy_str(copy, "memory_graduation_line"),
                &[("name", &name), ("count", &rec)],
            ));
        }
        if !lines.is_empty() {
            let gcount = lines.len().to_string();
            let mut block = vec![format_template(
                copy_str(copy, "memory_graduations_title"),
                &[("count", &gcount)],
            )];
            block.extend(lines);
            sections.push(block.join("\n"));
        }
    }

    if sections.is_empty() {
        return json!({ "text": Value::Null, "counts": {} });
    }

    let window = if let Some(prev) = previous {
        let since = window_since(Some(prev));
        format_template(
            copy_str(copy, "window_since"),
            &[("since", &since), ("now", stamp_str)],
        )
    } else {
        format_template(copy_str(copy, "window_day"), &[("date", date_str)])
    };
    let action = if !questions.is_empty() || !faults.is_empty() {
        if normalize_language(Some(lang)) == "en" {
            "What you need to do: review the items above and reply with your decision."
        } else {
            "需要你做什么：请查看上面的待决项并回复你的决定。"
        }
    } else if normalize_language(Some(lang)) == "en" {
        "What you need to do: no action needed."
    } else {
        "需要你做什么：无需操作。"
    };
    let text = crate::channels::reporting::gate_owner_copy(&format!(
        "📋 {} — {stamp_str}\n{window}\n\n{}\n\n{action}",
        copy_str(copy, "title"),
        sections.join("\n\n")
    ));
    let mut counts = Map::new();
    counts.insert("questions".to_string(), json!(questions.len()));
    counts.insert("overdue".to_string(), json!(overdue.len()));
    counts.insert("faults".to_string(), json!(faults.len()));
    counts.insert("deliveries".to_string(), json!(deliveries.len()));
    counts.insert("silent_projects".to_string(), json!(silent.len()));
    counts.insert(
        "memory_graduations".to_string(),
        json!(memory_graduations.len()),
    );
    counts.insert("language".to_string(), json!(lang));
    if let Some(pc) = portfolio_counts {
        for (k, v) in pc {
            counts.insert(format!("portfolio_{k}"), v.clone());
        }
    }
    json!({ "text": text, "counts": Value::Object(counts) })
}

fn format_outbox_results(payload: &Value) -> Value {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut returned: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut observed: Vec<String> = Vec::new();

    for entry in entries {
        let label = entry.get("label").and_then(Value::as_str).unwrap_or("");
        let ok = entry.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let detail = entry
                .get("error_detail")
                .and_then(Value::as_str)
                .unwrap_or("error");
            observed.push(format!(
                "{label}=enqueue failed ({detail}; commit/delivery unknown)"
            ));
            failed.push(label.to_string());
            continue;
        }
        returned.push(label.to_string());
        let state = entry.get("state").and_then(Value::as_str);
        let display = match state {
            Some("sent") => "marked sent",
            Some(s @ ("draft" | "queued" | "sending" | "unknown" | "failed" | "discarded")) => s,
            _ => "status unavailable",
        };
        observed.push(format!("{label}={display}"));
        if matches!(state, Some("failed" | "discarded")) {
            failed.push(label.to_string());
        }
    }
    let details = observed.join(", ");
    let prefix = if failed.is_empty() { "" } else { "FAILED: " };
    let reason = if !failed.is_empty() {
        format!("FAILED: Digest enqueue results: {details}")
    } else {
        "No available command chat".to_string()
    };
    json!({
        "returned": returned,
        "failed": failed,
        "details": details,
        "prefix": prefix,
        "reason": reason,
    })
}

/// Strongly-typed entry point for legacy digest body rendering (replaces `router.digest.render`).
pub fn render_digest(payload: &Value) -> Value {
    render_digest_body(payload)
}

/// Build a strongly-typed [`ReportEnvelope::ProgressDigest`] from structured digest inputs.
///
/// Returns `None` when there is zero substantive progress, blockers, faults,
/// or silent projects (enforcing no-spam silence when nothing changed).
/// Sanitizes internal conversation IDs / UUIDs / raw JSON out of owner copy.
#[allow(clippy::too_many_arguments)]
pub fn build_progress_digest_envelope(
    window_label: &str,
    questions: &[Value],
    overdue: &[Value],
    faults: &[Value],
    deliveries: &[Value],
    silent_projects: &[String],
    cost_overview: Option<CostOverview>,
    lang: &str,
) -> Option<ReportEnvelope> {
    build_progress_digest_envelope_with_graduations(
        window_label,
        questions,
        overdue,
        faults,
        deliveries,
        silent_projects,
        &[],
        cost_overview,
        lang,
    )
}

/// Build a strongly-typed [`ReportEnvelope::ProgressDigest`] including pending
/// ≥3× recurring memory graduation candidates.
#[allow(clippy::too_many_arguments)]
pub fn build_progress_digest_envelope_with_graduations(
    window_label: &str,
    questions: &[Value],
    overdue: &[Value],
    faults: &[Value],
    deliveries: &[Value],
    silent_projects: &[String],
    memory_graduations_raw: &[Value],
    cost_overview: Option<CostOverview>,
    lang: &str,
) -> Option<ReportEnvelope> {
    let is_en = normalize_language(Some(lang)) == "en";
    let mut progress: Vec<DigestItem> = Vec::new();
    for d in deliveries {
        let title = sanitize_owner_copy(&py_str_or_empty(d.get("title")));
        if title.is_empty() {
            continue;
        }
        let proj = py_str_or_empty(d.get("project"));
        let project = if proj.is_empty() {
            None
        } else {
            Some(project_name(d.get("project")))
        };
        progress.push(DigestItem {
            title,
            detail: None,
            project,
            state_key: None,
        });
    }

    let mut blockers: Vec<DigestItem> = Vec::new();
    for q in questions {
        let qtext = sanitize_owner_copy(&py_str_or_empty(q.get("question")));
        if qtext.is_empty() {
            continue;
        }
        let blocking = q.get("blocking").and_then(Value::as_bool).unwrap_or(false);
        let default_opt = sanitize_owner_copy(&py_str_or_empty(
            q.get("default").or_else(|| q.get("defaultText")),
        ));
        let detail = if !default_opt.is_empty() {
            Some(if is_en {
                format!("default: {default_opt}")
            } else {
                format!("默认方案：{default_opt}")
            })
        } else if blocking {
            Some(if is_en {
                "blocking".to_string()
            } else {
                "阻塞等待拍板".to_string()
            })
        } else {
            None
        };
        let proj_raw = py_str_or_empty(q.get("projectPath").or_else(|| q.get("project")));
        let project = if proj_raw.is_empty() {
            None
        } else {
            Some(project_name(Some(&json!(proj_raw))))
        };
        blockers.push(DigestItem {
            title: qtext,
            detail,
            project,
            state_key: None,
        });
    }
    for item in overdue {
        let title = sanitize_owner_copy(&py_str_or_empty(item.get("title")));
        if title.is_empty() {
            continue;
        }
        let proj_raw = py_str_or_empty(item.get("project"));
        let project = if proj_raw.is_empty() {
            None
        } else {
            Some(project_name(item.get("project")))
        };
        let due = stamp(item.get("dueAt"));
        blockers.push(DigestItem {
            title,
            detail: Some(if is_en {
                format!("overdue (due {due})")
            } else {
                format!("已超期（截止 {due}）")
            }),
            project,
            state_key: None,
        });
    }

    // Semantically parse and group all open faults by `(semantic_kind, scope)`
    // into `incidents` (NEVER dumping 42 raw `• fault` lines or impersonating
    // owner decision blockers, and NEVER baking volatile occurrence counts into
    // `state_key`!).
    struct IncidentGroup {
        semantic_kind: String,
        scope_label: Option<String>,
        latest_detail: String,
        latest_seen_ms: i64,
        signal_count: usize,
        affected_conversations: BTreeSet<String>,
    }
    let mut incident_groups: BTreeMap<(String, String), IncidentGroup> = BTreeMap::new();
    for sig in faults {
        let Some(parsed) = parse_fault_signal(sig) else {
            continue;
        };
        let scope_label = if !parsed.channel.is_empty() {
            let lbl = channel_trait_str(&parsed.channel, "label");
            Some(if lbl.is_empty() {
                parsed.channel.clone()
            } else {
                lbl.to_owned()
            })
        } else if !parsed.project_path.is_empty() {
            let pname = project_name(Some(&json!(parsed.project_path)));
            if pname.is_empty() {
                None
            } else {
                Some(pname)
            }
        } else {
            None
        };
        let kind_key = if parsed.semantic_kind.is_empty() {
            "execution_issue".to_owned()
        } else {
            parsed.semantic_kind.clone()
        };
        let scope_key = scope_label.clone().unwrap_or_default();
        let entry = incident_groups
            .entry((kind_key.clone(), scope_key))
            .or_insert_with(|| IncidentGroup {
                semantic_kind: kind_key,
                scope_label: scope_label.clone(),
                latest_detail: parsed.detail.clone(),
                latest_seen_ms: parsed.last_seen_ms,
                signal_count: 0,
                affected_conversations: BTreeSet::new(),
            });
        entry.signal_count += 1;
        if !parsed.conversation_id.is_empty() {
            entry.affected_conversations.insert(parsed.conversation_id);
        }
        if !parsed.detail.is_empty()
            && (entry.latest_detail.is_empty() || parsed.last_seen_ms >= entry.latest_seen_ms)
        {
            entry.latest_detail = parsed.detail;
            entry.latest_seen_ms = parsed.last_seen_ms;
        }
    }

    let incidents: Vec<DigestItem> = incident_groups
        .into_iter()
        .map(|((kind_key, scope_key), group)| {
            let title = fault_kind_display_title(&group.semantic_kind, is_en);
            let affected_n = group.affected_conversations.len().max(group.signal_count);
            let detail = match (group.latest_detail.is_empty(), affected_n > 1) {
                (false, true) => Some(if is_en {
                    format!("{} ({affected_n} items affected)", group.latest_detail)
                } else {
                    format!("{}（涉及 {affected_n} 项）", group.latest_detail)
                }),
                (false, false) => Some(group.latest_detail),
                (true, true) => Some(if is_en {
                    format!("{affected_n} items affected")
                } else {
                    format!("涉及 {affected_n} 项")
                }),
                (true, false) => None,
            };
            DigestItem {
                title,
                detail,
                project: group.scope_label,
                state_key: Some(format!("incident:{kind_key}:{scope_key}")),
            }
        })
        .collect();

    let silent: Vec<String> = silent_projects
        .iter()
        .map(|s| sanitize_owner_copy(s))
        .filter(|s| !s.is_empty())
        .collect();

    let memory_graduations: Vec<DigestItem> = memory_graduations_raw
        .iter()
        .filter_map(|item| {
            let name = sanitize_owner_copy(
                item.get("name")
                    .or_else(|| item.get("title"))
                    .or_else(|| item.get("summary"))
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            if name.is_empty() {
                return None;
            }
            let rec = item
                .get("recurrence_count")
                .or_else(|| item.get("recurrenceCount"))
                .and_then(Value::as_u64)
                .unwrap_or(3);
            let detail = if is_en {
                format!("reused {rec}× · promote to Skill / rule in Memory")
            } else {
                format!("已复用 {rec}× · 可在 Memory 一键晋升为 Skill / 规则")
            };
            Some(DigestItem {
                title: name,
                detail: Some(detail),
                project: None,
                state_key: None,
            })
        })
        .collect();

    if progress.is_empty()
        && blockers.is_empty()
        && incidents.is_empty()
        && silent.is_empty()
        && memory_graduations.is_empty()
    {
        return None;
    }

    let health = if !incidents.is_empty() {
        DigestHealth::Degraded
    } else if !blockers.is_empty() || !silent.is_empty() {
        DigestHealth::Attention
    } else {
        DigestHealth::Healthy
    };
    let health_summary = if is_en {
        if memory_graduations.is_empty() {
            format!(
                "{} progress, {} blocker(s), {} incident(s)",
                progress.len(),
                blockers.len(),
                incidents.len()
            )
        } else {
            format!(
                "{} progress, {} blocker(s), {} incident(s), {} ready to promote",
                progress.len(),
                blockers.len(),
                incidents.len(),
                memory_graduations.len()
            )
        }
    } else if memory_graduations.is_empty() {
        format!(
            "推进 {} 项 · 待决/超期 {} 项 · 异常 {} 项",
            progress.len(),
            blockers.len(),
            incidents.len()
        )
    } else {
        format!(
            "推进 {} 项 · 待决/超期 {} 项 · 异常 {} 项 · 待晋升经验 {} 项",
            progress.len(),
            blockers.len(),
            incidents.len(),
            memory_graduations.len()
        )
    };

    Some(
        ReportEnvelope::progress_digest(
            lang,
            if is_en {
                "Global Router"
            } else {
                "总负责人"
            },
            window_label,
            health,
            health_summary,
            progress,
            blockers,
            cost_overview,
            silent,
        )
        .with_incidents(incidents)
        .with_memory_graduations(memory_graduations),
    )
}

/// Render a [`ReportEnvelope::ProgressDigest`] for `channel` ONLY when it has
/// substantive content that differs from the previous delivered state for that
/// topic (pure state-change deduplication, zero magic cooldown windows).
pub fn render_digest_for_channel(
    topic_key: &str,
    envelope: &ReportEnvelope,
    channel: &str,
    dedup: &mut ReportDeduplicator,
) -> Option<RenderedMessage> {
    if !dedup.check_and_record(topic_key, envelope) {
        return None;
    }
    Some(render_report_for_channel(envelope, channel))
}

/// Build the low-noise owner-readable liveness update ("still in progress"
/// plus current stage / next step) as a regular [`ReportEnvelope::ProgressDigest`],
/// so it renders through the same channel renderer and outbox as every other report.
pub fn build_liveness_progress_envelope(lang: &str, activity: &ProgressActivity) -> ReportEnvelope {
    let is_en = normalize_language(Some(lang)) == "en";
    let copy = messages_for(Some(lang));
    let title = copy_str(copy, "liveness_title").to_owned();
    let stage = format_template(
        copy_str(copy, "liveness_stage"),
        &[("stage", &activity.stage)],
    );
    let detail = match activity.next_step.as_deref() {
        Some(next) if !next.is_empty() => format!(
            "{stage} · {}",
            format_template(copy_str(copy, "liveness_next"), &[("next", next)])
        ),
        _ => stage,
    };
    ReportEnvelope::progress_digest(
        lang,
        if is_en {
            "Global Router"
        } else {
            "总负责人"
        },
        "",
        DigestHealth::Healthy,
        title.clone(),
        vec![DigestItem {
            title,
            detail: Some(detail),
            project: None,
            state_key: None,
        }],
        vec![],
        None,
        vec![],
    )
}

/// Owner-facing progress gate for `channel`: emits a rendered message through
/// the existing channel renderer whenever `dedup` reports a substantive state
/// change (stage advance / completion / blocker appear or resolve / owner
/// decision / delivery) or a liveness update once per
/// [`crate::channels::reporting::PROGRESS_LIVENESS_CONTRACT_MS`] while work is
/// active with unchanged state. Idle work emits nothing.
///
/// Reuses `render_report_for_channel`; callers enqueue the returned message via
/// the existing channel outbox (`channels.v1`), never a second send path.
#[allow(clippy::too_many_arguments)]
pub fn render_progress_for_channel(
    topic_key: &str,
    envelope: Option<&ReportEnvelope>,
    activity: Option<&ProgressActivity>,
    channel: &str,
    dedup: &mut ReportDeduplicator,
    now_ms: i64,
    lang: &str,
) -> Option<(RenderedMessage, ProgressEmission)> {
    match dedup.evaluate_progress(topic_key, envelope, activity, now_ms) {
        ProgressEmission::Substantive => {
            let env = match envelope.filter(|e| e.has_substantive_content()) {
                Some(env) => env.clone(),
                // State cleared (e.g. blocker resolved): announce it through the
                // same liveness envelope so the owner sees the update.
                None => build_liveness_progress_envelope(lang, activity?),
            };
            Some((
                render_report_for_channel(&env, channel),
                ProgressEmission::Substantive,
            ))
        }
        ProgressEmission::Liveness => {
            let activity = activity?;
            let env = build_liveness_progress_envelope(lang, activity);
            Some((
                render_report_for_channel(&env, channel),
                ProgressEmission::Liveness,
            ))
        }
        ProgressEmission::Suppressed => None,
    }
}

pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        "project_name" => Ok(json!({ "name": project_name(payload.get("path")) })),
        "stamp" => Ok(json!({ "stamp": stamp(payload.get("milliseconds")) })),
        "window_since" => Ok(json!({ "window": window_since(payload.get("value")) })),
        "fault_section" => {
            let signals = payload
                .get("signals")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let copy = payload
                .get("copy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    messages_for(payload.get("language").and_then(Value::as_str)).clone()
                });
            let empty_titles = Map::new();
            let titles = payload
                .get("titles")
                .and_then(Value::as_object)
                .unwrap_or(&empty_titles);
            Ok(json!({ "section": fault_section(signals, &copy, titles) }))
        }
        "select_deliveries" => {
            let projects = payload
                .get("projects")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "deliveries": select_deliveries(projects) }))
        }
        "select_silent" => {
            let projects = payload
                .get("projects")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "silent": select_silent(projects) }))
        }
        "render" => Ok(render_digest_body(payload)),
        "format_outbox_results" => Ok(format_outbox_results(payload)),
        _ => Err(RpcError::unknown_op(format!("router.digest.{sub_op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_body_and_envelope_surface_pending_memory_graduations() {
        let payload = json!({
            "language": "zh",
            "now_ms": 1_760_000_000_000_i64,
            "memory_graduations": [
                {
                    "id": "mem-1",
                    "summary": "Symlink node_modules in worktrees",
                    "recurrence_count": 4
                },
                {
                    "id": "mem-2",
                    "summary": "Run make contracts before clippy",
                    "recurrence_count": 3
                }
            ]
        });
        let rendered = render_digest_body(&payload);
        assert_eq!(rendered["counts"]["memory_graduations"], 2);
        let text = rendered["text"]
            .as_str()
            .expect("graduation-only digest must produce non-null text");
        assert!(text.contains("Symlink node_modules"));
        assert!(text.contains("4"));
        assert!(text.contains("Run make contracts before clippy"));

        let grads = payload["memory_graduations"].as_array().unwrap();
        let env = build_progress_digest_envelope_with_graduations(
            "24h",
            &[],
            &[],
            &[],
            &[],
            &[],
            grads,
            None,
            "zh",
        )
        .expect("graduation-only payload should build envelope");
        let mut dedup = ReportDeduplicator::default();
        let feishu = render_digest_for_channel("digest:test", &env, "feishu", &mut dedup)
            .expect("graduation-only digest should emit");
        assert!(feishu.text.contains("Symlink node_modules"));
        assert!(feishu.fallback_text.contains("Symlink node_modules"));
        assert!(
            render_digest_for_channel("digest:test", &env, "feishu", &mut dedup).is_none(),
            "identical digest state must deduplicate"
        );
    }
}
