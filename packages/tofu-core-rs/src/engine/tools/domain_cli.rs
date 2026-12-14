//! Direct in-process dispatcher for pure-Rust domain tools.
//!
//! All domain tools routed from [`super::registry`] execute directly in-process
//! against typed Rust functions in the linked domain crates (`tofu-project`,
//! `tofu-channels-router`, etc.) with zero subprocess spawning and zero JSON-lines
//! RPC daemon bridges.

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::engine::cancel::CancelToken;
use crate::engine::types::ToolRun;

/// Default per-request ceiling retained for caller API compatibility.
pub const DEFAULT_DOMAIN_CLI_TIMEOUT: Duration = Duration::from_secs(60);

/// Pure-Rust domain targets addressable by [`DomainCliPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DomainKind {
    Project,
    Browser,
    ChannelsRouter,
    KnowledgeStudio,
    MediaStudio,
    Paper,
    Research,
    Orchestration,
}

impl DomainKind {
    /// Linked crate name for diagnostics and version/ping metadata.
    pub fn crate_name(self) -> &'static str {
        match self {
            Self::Project => "tofu-project",
            Self::Browser => "tofu-browser",
            Self::ChannelsRouter => "tofu-channels-router",
            Self::KnowledgeStudio => "tofu-knowledge-studio",
            Self::MediaStudio => "tofu-media-studio",
            Self::Paper => "tofu-paper",
            Self::Research => "tofu-research",
            Self::Orchestration => "tofu-orchestration",
        }
    }

    /// Diagnostic domain label.
    pub fn binary_name(self) -> &'static str {
        self.crate_name()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainCliError {
    UnknownOp { domain: DomainKind, op: String },
    Remote { error_type: String, message: String },
    Cancelled,
}

impl std::fmt::Display for DomainCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownOp { domain, op } => {
                write!(f, "unknown tool operation {}::{op}", domain.crate_name())
            }
            Self::Remote {
                error_type,
                message,
            } => write!(f, "{error_type}: {message}"),
            Self::Cancelled => write!(f, "domain tool request cancelled"),
        }
    }
}

impl std::error::Error for DomainCliError {}

fn remote_error_from_map(map: Map<String, Value>) -> DomainCliError {
    let error_type = map
        .get("error_type")
        .or_else(|| map.get("error_kind"))
        .or_else(|| map.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("DomainError")
        .to_owned();
    let message = map
        .get("error")
        .or_else(|| map.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("domain tool operation failed")
        .to_owned();
    DomainCliError::Remote {
        error_type,
        message,
    }
}

fn dispatch_in_process(
    domain: DomainKind,
    op: &str,
    payload: &Value,
) -> Result<Value, DomainCliError> {
    if matches!(op, "version" | "ping") {
        return Ok(json!({
            "ok": true,
            "crate": domain.crate_name(),
            "engine": "pure-rust",
        }));
    }

    match domain {
        DomainKind::Project => {
            let res = match op {
                "pd_dag_compile_and_pump" => tofu_project::dag_rpc::compile_and_pump(payload),
                "pd_dag_mark_running" => tofu_project::dag_rpc::mark_running(payload),
                "pd_dag_step_heartbeat" => tofu_project::dag_rpc::step_heartbeat(payload),
                "pd_dag_on_code_complete" => tofu_project::dag_rpc::on_code_complete(payload),
                "pd_dag_on_verified" => tofu_project::dag_rpc::on_verified(payload),
                "pd_dag_park_redline" => tofu_project::dag_rpc::park_redline(payload),
                "pd_dag_resolve_redline" => tofu_project::dag_rpc::resolve_redline(payload),
                "pd_dag_cancel_directive" => tofu_project::dag_rpc::cancel_directive(payload),
                "pd_dag_watchdog_sweep" => tofu_project::dag_rpc::watchdog_sweep(payload),
                "pd_dag_board_snapshot" => tofu_project::dag_rpc::board_snapshot(payload),
                "project_info" => {
                    let root = payload
                        .get("repo_root")
                        .or_else(|| payload.get("path"))
                        .and_then(Value::as_str)
                        .unwrap_or(".");
                    let key = tofu_project::green_spine::IntegrationRadar::canonical_repo_key(
                        Path::new(root),
                    );
                    let cache_env = tofu_project::git_lanes_engine::shared_build_cache_env();
                    return Ok(json!({
                        "ok": true,
                        "repo_key": key,
                        "shared_build_cache_env": cache_env,
                        "bridged_dependencies": tofu_project::git_lanes_engine::BRIDGED_DEPENDENCIES,
                    }));
                }
                _ => {
                    return Err(DomainCliError::UnknownOp {
                        domain,
                        op: op.to_owned(),
                    })
                }
            };
            res.map_err(|err| remote_error_from_map(err.to_response_map()))
        }
        DomainKind::ChannelsRouter => {
            let res = match op {
                "router.decision.evaluate" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_decision(
                        "evaluate", payload,
                    )
                }
                "router.decision.resolve" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_decision(
                        "resolve", payload,
                    )
                }
                "router.decision.sweep" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_decision("sweep", payload)
                }
                "router.directive.emit" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_directive("emit", payload)
                }
                "router.directive.revoke" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_directive(
                        "revoke", payload,
                    )
                }
                "router.memo.rework" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_memo("rework", payload)
                }
                _ => {
                    return Err(DomainCliError::UnknownOp {
                        domain,
                        op: op.to_owned(),
                    })
                }
            };
            res.map_err(|err| DomainCliError::Remote {
                error_type: err.error_type,
                message: err.message,
            })
        }
        DomainKind::MediaStudio => dispatch_media_studio(op, payload),
        DomainKind::Paper => dispatch_paper(op, payload),
        DomainKind::Research => dispatch_research(op, payload),
        DomainKind::KnowledgeStudio => dispatch_knowledge_studio(op, payload),
        DomainKind::Orchestration => dispatch_orchestration(op, payload),
        DomainKind::Browser => dispatch_browser_domain(op, payload),
    }
}

fn dispatch_media_studio(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let media_err = |message: String| DomainCliError::Remote {
        error_type: "MediaStudioError".to_owned(),
        message,
    };
    match op {
        "motion_plan" | "motion_video_storyboard_check" => {
            let scenes_val = payload.get("scenes").unwrap_or(payload);
            let findings =
                tofu_media_studio::motion::gates::check_storyboard(scenes_val, [0.5, 18.0], 0.25);
            Ok(json!({
                "ok": findings.is_empty(),
                "findings": findings,
            }))
        }
        "motion_render" | "produce_video" => {
            tofu_media_studio::motion::cinema::dispatch_cinema_op("cinema_render_cutlist", payload)
                .map_err(media_err)
        }
        "slides_plan" => tofu_media_studio::slides::deck_composer::plan_slide_deck(payload)
            .map_err(|e| media_err(e.to_string())),
        "slides_render" | "slides_create" | "produce_slides" => {
            let has_deck_payload = payload.get("deck").is_some()
                || payload.get("slides").is_some()
                || payload.get("pages").is_some();
            if has_deck_payload && payload.get("out_path").is_some() {
                tofu_media_studio::slides::deck_composer::export_deck_with_sidecar(payload)
                    .map_err(|e| media_err(e.to_string()))
            } else if let Some(page) = payload.get("page") {
                let width = payload.get("width").and_then(Value::as_i64).unwrap_or(1280);
                let height = payload.get("height").and_then(Value::as_i64).unwrap_or(720);
                let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
                let theme = payload.get("theme").unwrap_or(&Value::Null);
                let chart_font = payload
                    .get("chart_font")
                    .and_then(Value::as_str)
                    .unwrap_or("MiSans");
                let fonts_css = payload
                    .get("fonts_css")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let findings = tofu_media_studio::slides::author::validate_page_data(
                    payload.get("title").and_then(Value::as_str).unwrap_or(""),
                    [width, height],
                    theme,
                    root,
                    payload
                        .get("page_path")
                        .and_then(Value::as_str)
                        .unwrap_or("slide-1.yaml"),
                    page,
                    payload.get("brief"),
                    payload.get("lang").and_then(Value::as_str).unwrap_or("en"),
                );
                let font_map = std::collections::HashMap::new();
                let rendered = tofu_media_studio::slides::render_html::render_page_html(
                    width, height, root, theme, page, &font_map, chart_font, fonts_css,
                );
                Ok(json!({
                    "ok": findings.is_empty(),
                    "validation_findings": findings,
                    "rendered": rendered,
                }))
            } else {
                Err(media_err(
                    "produce_slides requires {out_path, slides|deck|pages} for editable PPTX export or {page} for HTML/QA rendering".into(),
                ))
            }
        }
        "patch_slides" => {
            tofu_media_studio::slides::deck_composer::patch_deck_from_payload(payload)
                .map_err(|e| media_err(e.to_string()))
        }
        "restyle_slides" => {
            tofu_media_studio::slides::deck_composer::restyle_deck_from_payload(payload)
                .map_err(|e| media_err(e.to_string()))
        }
        "revert_slides" => {
            let raw_path = payload
                .get("path")
                .or_else(|| payload.get("pptx_path"))
                .or_else(|| payload.get("source_path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| media_err("revert_slides requires 'path'".into()))?;
            let action = payload
                .get("history_action")
                .or_else(|| payload.get("action"))
                .and_then(Value::as_str)
                .or(Some("undo"));
            let version = payload
                .get("restore_version")
                .or_else(|| payload.get("version"))
                .and_then(Value::as_u64);
            tofu_media_studio::slides::deck_composer::navigate_deck_history(
                Path::new(raw_path),
                if version.is_some() { None } else { action },
                version,
            )
            .map_err(|e| media_err(e.to_string()))
        }
        "slides_qa" | "slides_inspect" => {
            if let Some(pptx_path) = payload
                .get("pptx_path")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
            {
                let expected = payload
                    .get("expected_pages")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let mut qa =
                    tofu_media_studio::slides::pptx_qa::inspect_pptx_package(pptx_path, expected);
                if let Ok(manifest) =
                    tofu_media_studio::slides::deck_composer::inspect_deck_manifest(Path::new(
                        pptx_path,
                    ))
                {
                    if let Some(obj) = qa.as_object_mut() {
                        obj.insert("path".into(), json!(pptx_path));
                        obj.insert("pptx_path".into(), json!(pptx_path));
                        obj.insert("editable".into(), manifest["editable"].clone());
                        obj.insert("theme_preset".into(), manifest["theme_preset"].clone());
                        obj.insert("theme_colors".into(), manifest["theme_colors"].clone());
                        if let Some(pages) = manifest.get("pages").and_then(Value::as_array) {
                            let outline: Vec<Value> = pages
                                .iter()
                                .map(|p| {
                                    json!({
                                        "page": p["page"],
                                        "title": p["title"],
                                        "layout": p["layout"],
                                        "element_count": p["elements"].as_array().map(Vec::len).unwrap_or(0),
                                        "has_notes": p["notes"].as_str().is_some_and(|s| !s.trim().is_empty()),
                                    })
                                })
                                .collect();
                            obj.insert("pages_outline".into(), Value::Array(outline));
                        }
                    }
                }
                Ok(qa)
            } else if let Some(page) = payload.get("page") {
                let width = payload.get("width").and_then(Value::as_i64).unwrap_or(1280);
                let height = payload.get("height").and_then(Value::as_i64).unwrap_or(720);
                let findings = tofu_media_studio::slides::author::validate_page_data(
                    payload.get("title").and_then(Value::as_str).unwrap_or(""),
                    [width, height],
                    payload.get("theme").unwrap_or(&Value::Null),
                    payload.get("root").and_then(Value::as_str).unwrap_or(""),
                    payload
                        .get("page_path")
                        .and_then(Value::as_str)
                        .unwrap_or("slide-1.yaml"),
                    page,
                    payload.get("brief"),
                    payload.get("lang").and_then(Value::as_str).unwrap_or("en"),
                );
                Ok(json!({
                    "ok": findings.is_empty(),
                    "findings": findings,
                }))
            } else {
                Err(media_err(
                    "slides_qa requires pptx_path/path or page".into(),
                ))
            }
        }
        "slides_import" => {
            let pptx_path = payload
                .get("pptx_path")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .ok_or_else(|| media_err("pptx_path is required".into()))?;
            let meta = tofu_media_studio::slides::import_pptx::pptx_template_metadata(pptx_path)
                .map_err(|e| media_err(e.to_string()))?;
            let geom = tofu_media_studio::slides::import_pptx::pptx_geometry(pptx_path)
                .map_err(|e| media_err(e.to_string()))?;
            Ok(json!({"ok": true, "metadata": meta, "geometry": geom}))
        }
        _ => tofu_media_studio::motion::cinema::dispatch_cinema_op(op, payload).map_err(media_err),
    }
}

fn dispatch_paper(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let paper_err = |message: String| DomainCliError::Remote {
        error_type: "PaperError".to_owned(),
        message,
    };
    match op {
        "paper_cite" | "paper_cite_audit" => {
            if let Some(id) = payload.get("identifier").and_then(Value::as_str) {
                let (kind, canonical) = tofu_paper::bib_citations::identifier_kind(id)
                    .map_err(|e| paper_err(e.to_string()))?;
                return Ok(json!({"ok": true, "kind": kind, "canonical": canonical}));
            }
            if let (Some(entry), Some(work)) = (payload.get("entry"), payload.get("work")) {
                let norm = tofu_paper::bib_citations::normalize_work(work);
                let e_title = entry.get("title").and_then(Value::as_str).unwrap_or("");
                let w_title = norm.get("title").and_then(Value::as_str).unwrap_or("");
                let sim = tofu_paper::bib_citations::title_similarity(e_title, w_title);
                let verdict = tofu_paper::bib_citations::classify_citation(entry, Some(&norm), sim);
                let (key, bibtex) = tofu_paper::bib_citations::synthesize_bibtex(&norm, "article");
                return Ok(json!({
                    "ok": true,
                    "similarity": sim,
                    "verdict": verdict,
                    "synthesized_key": key,
                    "bibtex": bibtex,
                }));
            }
            let tex_files: Vec<(String, String)> = payload
                .get("tex_files")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|r| {
                            Some((
                                r.get("path")?.as_str()?.to_owned(),
                                r.get("text")?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut bib_files: Vec<(String, String)> = payload
                .get("bib_files")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|r| {
                            Some((
                                r.get("path")?.as_str()?.to_owned(),
                                r.get("text")?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(bib_text) = payload.get("bib_text").and_then(Value::as_str) {
                bib_files.push(("references.bib".into(), bib_text.to_owned()));
            }
            if tex_files.is_empty() && bib_files.is_empty() {
                return Err(paper_err(
                    "paper_cite requires identifier, {entry, work}, bib_text, or {tex_files, bib_files}".into(),
                ));
            }
            let findings =
                tofu_paper::bib_citations::audit_citations_from_texts(&tex_files, &bib_files, &[]);
            let entries: Vec<Value> = bib_files
                .iter()
                .flat_map(|(path, text)| tofu_paper::bib_citations::collect_bib_entries(text, path))
                .collect();
            Ok(json!({
                "ok": findings.is_empty(),
                "bib_entry_count": entries.len(),
                "entries": entries,
                "findings": findings,
            }))
        }
        "paper_review" => {
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("venues");
            match action {
                "venues" => Ok(json!({
                    "ok": true,
                    "venues": tofu_paper::review::list_venues(None),
                })),
                "finalize" => {
                    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
                    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
                    let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
                    let cleaned = tofu_paper::review::finalize_review_body(body, lang);
                    let extracted = tofu_paper::review::extract_review_values(&cleaned, title);
                    Ok(json!({"ok": true, "body": cleaned, "extracted": extracted}))
                }
                "classify_openreview" => {
                    let elements = payload
                        .get("elements")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let classified = tofu_paper::review::classify_review_form(elements);
                    let plan = payload
                        .get("values")
                        .map(|vals| tofu_paper::review::build_fill_plan(&classified, vals));
                    Ok(json!({"ok": true, "classified": classified, "fill_plan": plan}))
                }
                "scaffold" => {
                    let title = payload
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Untitled Paper");
                    let sections: Vec<String> = payload
                        .get("sections")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_else(|| {
                            vec![
                                "Introduction".into(),
                                "Related Work".into(),
                                "Method".into(),
                                "Experiments".into(),
                                "Conclusion".into(),
                            ]
                        });
                    let bib = payload
                        .get("bibliography")
                        .and_then(Value::as_str)
                        .unwrap_or("references");
                    Ok(json!({
                        "ok": true,
                        "scaffold": tofu_paper::review::build_scaffold(title, &sections, bib),
                    }))
                }
                other => Err(paper_err(format!("unknown paper_review action {other:?}"))),
            }
        }
        "paper_search" => {
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
            let arxiv_id = tofu_paper::bib_citations::extract_arxiv_id(query);
            if arxiv_id.is_none() && !query.is_empty() {
                tofu_paper::bib_citations::validate_arxiv_free_text_query(query)
                    .map_err(|e| paper_err(e.to_string()))?;
            }
            let reranked = payload
                .get("candidates")
                .and_then(Value::as_array)
                .map(|c| tofu_paper::bib_citations::rerank_by_title(query, c));
            Ok(json!({
                "ok": true,
                "query": query,
                "arxiv_id": arxiv_id,
                "reranked": reranked,
            }))
        }
        "paper_read" => {
            let bib = payload
                .get("bib_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tex = payload
                .get("tex_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (entries, duplicates) = tofu_paper::bib_citations::parse_bib_entries(
                bib,
                tofu_paper::bib_citations::MAX_BIB_ENTRIES,
            );
            let stripped_tex = tofu_paper::bib_citations::strip_tex_comments(tex);
            Ok(json!({
                "ok": true,
                "bib_entries": entries,
                "duplicate_keys": duplicates,
                "tex_chars_no_comments": stripped_tex.len(),
            }))
        }
        "paper_compile" | "produce_paper" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled Paper");
            let sections: Vec<String> = payload
                .get("sections")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec![
                        "Introduction".into(),
                        "Method".into(),
                        "Experiments".into(),
                        "Conclusion".into(),
                    ]
                });
            let bib = payload
                .get("bibliography")
                .and_then(Value::as_str)
                .unwrap_or("references");
            Ok(json!({
                "ok": true,
                "scaffold": tofu_paper::review::build_scaffold(title, &sections, bib),
                "next_step": "Write the generated .tex/.bib files and invoke paper_build to compile and inspect TeX diagnostics.",
            }))
        }
        _ => Err(DomainCliError::UnknownOp {
            domain: DomainKind::Paper,
            op: op.to_owned(),
        }),
    }
}

fn slugify_report_filename(topic: &str) -> String {
    let mut slug = String::with_capacity(topic.len().min(64));
    let mut prev_dash = false;
    for ch in topic.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 60 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "report.md".to_owned()
    } else {
        format!("{trimmed}.md")
    }
}

fn build_report_markdown(
    topic: &str,
    title: &str,
    depth: &str,
    summary: Option<&str>,
    content: Option<&str>,
    sections: &[Value],
    sources: &[String],
    findings: &[String],
    recommendations: &[String],
    decision_appendix: Option<&Value>,
) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("---\n");
    out.push_str(&format!(
        "title: {}\n",
        serde_json::to_string(title).unwrap_or_else(|_| "\"Report\"".into())
    ));
    out.push_str(&format!(
        "topic: {}\n",
        serde_json::to_string(topic).unwrap_or_else(|_| "\"\"".into())
    ));
    out.push_str(&format!(
        "depth: {}\n",
        serde_json::to_string(depth).unwrap_or_else(|_| "\"standard\"".into())
    ));
    out.push_str("generated_by: \"tofu-research\"\n");
    out.push_str("---\n\n");
    out.push_str(&format!("# {title}\n\n"));

    if let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("## Executive Summary\n\n");
        out.push_str(s);
        out.push_str("\n\n");
    }
    if let Some(body) = content.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(body);
        out.push_str("\n\n");
    }
    if !sections.is_empty() {
        for (idx, sec) in sections.iter().enumerate() {
            match sec {
                Value::String(s) if !s.trim().is_empty() => {
                    out.push_str(&format!("## {}\n\n", s.trim()));
                }
                Value::Object(obj) => {
                    let heading = obj
                        .get("heading")
                        .or_else(|| obj.get("title"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Section {}", idx + 1));
                    out.push_str(&format!("## {heading}\n\n"));
                    if let Some(body) = obj
                        .get("content")
                        .or_else(|| obj.get("body"))
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        out.push_str(body);
                        out.push_str("\n\n");
                    }
                }
                _ => {}
            }
        }
    } else if content.map(str::trim).unwrap_or("").is_empty() {
        out.push_str("## Scope & Overview\n\n");
        out.push_str(&format!(
            "Structured analysis report for **{topic}** (depth: `{depth}`).\n\n"
        ));
    }
    if !findings.is_empty() {
        out.push_str("## Key Findings\n\n");
        for item in findings {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }
    if !recommendations.is_empty() {
        out.push_str("## Recommendations\n\n");
        for item in recommendations {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }
    if !sources.is_empty() {
        out.push_str("## Sources & References\n\n");
        for (idx, src) in sources.iter().enumerate() {
            out.push_str(&format!("{}. {src}\n", idx + 1));
        }
        out.push('\n');
    }
    if let Some(appendix) = decision_appendix {
        out.push_str("## Research Protocol Audit\n\n```json\n");
        if let Ok(pretty) = serde_json::to_string_pretty(appendix) {
            out.push_str(&pretty);
            out.push('\n');
        }
        out.push_str("```\n");
    }
    out
}

fn dispatch_research(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let research_err = |message: String| DomainCliError::Remote {
        error_type: "ResearchError".to_owned(),
        message,
    };
    match op {
        "produce_report" => {
            let topic = payload
                .get("topic")
                .or_else(|| payload.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(topic) = topic {
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(topic);
                let depth = payload
                    .get("depth")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("standard");
                let summary = payload
                    .get("summary")
                    .or_else(|| payload.get("executive_summary"))
                    .and_then(Value::as_str);
                let content = payload
                    .get("content")
                    .or_else(|| payload.get("markdown"))
                    .or_else(|| payload.get("body"))
                    .and_then(Value::as_str);
                let sections: Vec<Value> = payload
                    .get("sections")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let sources: Vec<String> = payload
                    .get("sources")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let findings: Vec<String> = payload
                    .get("findings")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let recommendations: Vec<String> = payload
                    .get("recommendations")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                let decision_appendix = if payload.get("protocol").is_some()
                    || payload.get("runs").is_some()
                {
                    let protocol = payload.get("protocol").unwrap_or(payload);
                    let runs = payload
                        .get("runs")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let claims = payload
                        .get("claims")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let history = payload.get("history");
                    Some(json!({
                        "decision": tofu_research::research::decisions::research_decision(protocol, runs, history),
                        "manuscript_audit": tofu_research::research::decisions::manuscript_audit(runs, claims, history, Some(protocol)),
                    }))
                } else {
                    None
                };

                let markdown = build_report_markdown(
                    topic,
                    title,
                    depth,
                    summary,
                    content,
                    &sections,
                    &sources,
                    &findings,
                    &recommendations,
                    decision_appendix.as_ref(),
                );
                let out_path = if let Some(explicit) = payload
                    .get("out_path")
                    .or_else(|| payload.get("output_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    std::path::PathBuf::from(explicit)
                } else {
                    let ws = payload
                        .get("workspace")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            research_err("produce_report requires `out_path` or a workspace".into())
                        })?;
                    Path::new(ws)
                        .join("reports")
                        .join(slugify_report_filename(topic))
                };
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| research_err(format!("create report dir: {e}")))?;
                }
                let tmp_path = out_path.with_extension("md.tmp");
                std::fs::write(&tmp_path, markdown.as_bytes())
                    .map_err(|e| research_err(format!("write report tmp: {e}")))?;
                std::fs::rename(&tmp_path, &out_path)
                    .map_err(|e| research_err(format!("commit report file: {e}")))?;
                let preview: String = markdown.chars().take(400).collect();
                return Ok(json!({
                    "ok": true,
                    "topic": topic,
                    "title": title,
                    "depth": depth,
                    "path": out_path.display().to_string(),
                    "bytes": markdown.len(),
                    "section_count": sections.len(),
                    "source_count": sources.len(),
                    "preview": preview,
                }));
            }
            // Fallback when called with protocol/runs only (legacy research_run shape)
            let protocol = payload.get("protocol").unwrap_or(payload);
            let runs = payload
                .get("runs")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let claims = payload
                .get("claims")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let history = payload.get("history");
            let decision =
                tofu_research::research::decisions::research_decision(protocol, runs, history);
            let audit = tofu_research::research::decisions::manuscript_audit(
                runs,
                claims,
                history,
                Some(protocol),
            );
            Ok(json!({
                "ok": true,
                "contract_version": tofu_research::research::program::PROGRAM_CONTRACT_VERSION,
                "decision": decision,
                "manuscript_audit": audit,
            }))
        }
        "research_run" | "research_plan" => {
            let protocol = payload.get("protocol").unwrap_or(payload);
            let runs = payload
                .get("runs")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let claims = payload
                .get("claims")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let history = payload.get("history");
            let decision =
                tofu_research::research::decisions::research_decision(protocol, runs, history);
            let audit = tofu_research::research::decisions::manuscript_audit(
                runs,
                claims,
                history,
                Some(protocol),
            );
            Ok(json!({
                "ok": true,
                "contract_version": tofu_research::research::program::PROGRAM_CONTRACT_VERSION,
                "decision": decision,
                "manuscript_audit": audit,
            }))
        }
        "research_status" | "research_search" => {
            let runs = payload
                .get("runs")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let unresolved = tofu_research::research::decisions::has_unresolved_evidence(
                runs,
                payload.get("history"),
                payload.get("protocol"),
            );
            Ok(json!({
                "ok": true,
                "contract_version": tofu_research::research::program::PROGRAM_CONTRACT_VERSION,
                "run_count": runs.len(),
                "has_unresolved_evidence": unresolved,
            }))
        }
        _ => Err(DomainCliError::UnknownOp {
            domain: DomainKind::Research,
            op: op.to_owned(),
        }),
    }
}

fn copy_dir_recursive_safe(src: &Path, dst: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    let mut files = 0usize;
    for entry in std::fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == "__pycache__" {
            continue;
        }
        let target = dst.join(&name);
        if file_type.is_dir() {
            files += copy_dir_recursive_safe(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target)
                .map_err(|e| format!("copy {}: {e}", entry.path().display()))?;
            files += 1;
        }
    }
    Ok(files)
}

fn is_valid_skill_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn dispatch_knowledge_studio(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let ks_err = |message: String| DomainCliError::Remote {
        error_type: "KnowledgeStudioError".to_owned(),
        message,
    };
    let workspace_root = payload
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    match op {
        "skills_list" => {
            let explicit = payload
                .get("skills_dir")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut roots: Vec<std::path::PathBuf> = Vec::new();
            if let Some(raw) = explicit {
                let p = Path::new(raw);
                if p.is_absolute() {
                    roots.push(p.to_path_buf());
                } else if let Some(ref ws) = workspace_root {
                    roots.push(ws.join(p));
                } else {
                    roots.push(p.to_path_buf());
                }
            } else if let Some(ref ws) = workspace_root {
                roots.push(ws.join(".agents/skills"));
                roots.push(ws.join(".codex/skills"));
            } else {
                roots.push(std::path::PathBuf::from(".agents/skills"));
            }
            let mut seen = std::collections::BTreeSet::new();
            let mut skills = Vec::new();
            for root in &roots {
                if let Ok(entries) = std::fs::read_dir(root) {
                    for entry in entries.flatten() {
                        let skill_dir = entry.path();
                        let skill_md = skill_dir.join("SKILL.md");
                        let id = entry.file_name().to_string_lossy().into_owned();
                        if skill_md.is_file() && seen.insert(id.clone()) {
                            if let Ok(meta) =
                                tofu_knowledge_studio::skills::installer::validate_skill_md(
                                    &skill_md,
                                )
                            {
                                let hints =
                                    tofu_knowledge_studio::skills::installer::detect_install_hints(
                                        &skill_dir,
                                    );
                                skills.push(json!({
                                    "id": id,
                                    "root": skill_dir.display().to_string(),
                                    "path": skill_md.display().to_string(),
                                    "meta": Value::Object(meta),
                                    "install_hints": hints,
                                }));
                            }
                        }
                    }
                }
            }
            let root_strings: Vec<String> =
                roots.iter().map(|r| r.display().to_string()).collect();
            Ok(json!({
                "ok": true,
                "root": root_strings.first().cloned().unwrap_or_default(),
                "roots": root_strings,
                "count": skills.len(),
                "skills": skills,
            }))
        }
        "skills_read" => {
            let path_str = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ks_err("path to SKILL.md is required".into()))?;
            let path_buf = {
                let p = Path::new(path_str);
                if p.is_absolute() {
                    p.to_path_buf()
                } else if let Some(ref ws) = workspace_root {
                    ws.join(p)
                } else {
                    p.to_path_buf()
                }
            };
            let resolved = if path_buf.is_dir() {
                path_buf.join("SKILL.md")
            } else {
                path_buf
            };
            let raw = std::fs::read_to_string(&resolved).map_err(|e| ks_err(e.to_string()))?;
            let (meta, body) = tofu_knowledge_studio::skills::parse_frontmatter(&raw);
            let hints = resolved
                .parent()
                .map(tofu_knowledge_studio::skills::installer::detect_install_hints)
                .unwrap_or_default();
            Ok(json!({
                "ok": true,
                "path": resolved.display().to_string(),
                "frontmatter": Value::Object(meta),
                "body": body,
                "install_hints": hints,
            }))
        }
        "skills_manage" => {
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("hash");
            match action {
                "hash" | "fingerprint" | "validate" | "install_hints" => {
                    let skill_root = payload
                        .get("skill_root")
                        .or_else(|| payload.get("path"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| ks_err("skill_root is required".into()))?;
                    let root_path = {
                        let p = Path::new(skill_root);
                        if p.is_absolute() {
                            p.to_path_buf()
                        } else if let Some(ref ws) = workspace_root {
                            ws.join(p)
                        } else {
                            p.to_path_buf()
                        }
                    };
                    let skill_md = root_path.join("SKILL.md");
                    let meta = if skill_md.is_file() {
                        Some(Value::Object(
                            tofu_knowledge_studio::skills::installer::validate_skill_md(&skill_md)
                                .map_err(|e| ks_err(e.to_string()))?,
                        ))
                    } else if action == "validate" {
                        return Err(ks_err(format!(
                            "SKILL.md not found under {}",
                            root_path.display()
                        )));
                    } else {
                        None
                    };
                    let sha =
                        tofu_knowledge_studio::skills::installer::canonical_skill_content_sha256(
                            &root_path,
                            16 * 1024 * 1024,
                        )
                        .map_err(|e| ks_err(e.to_string()))?;
                    let hints = tofu_knowledge_studio::skills::installer::detect_install_hints(
                        &root_path,
                    );
                    Ok(json!({
                        "ok": true,
                        "action": action,
                        "skill_root": root_path.display().to_string(),
                        "content_sha256": sha,
                        "meta": meta,
                        "install_hints": hints,
                    }))
                }
                "install" => {
                    let source_raw = payload
                        .get("source")
                        .or_else(|| payload.get("skill_root"))
                        .or_else(|| payload.get("path"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| ks_err("install requires `source` path or zip".into()))?;
                    let source_path = {
                        let p = Path::new(source_raw);
                        if p.is_absolute() {
                            p.to_path_buf()
                        } else if let Some(ref ws) = workspace_root {
                            ws.join(p)
                        } else {
                            p.to_path_buf()
                        }
                    };
                    let skills_parent = if let Some(raw_dir) = payload
                        .get("skills_dir")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        std::path::PathBuf::from(raw_dir)
                    } else if let Some(ref ws) = workspace_root {
                        ws.join(".agents/skills")
                    } else {
                        return Err(ks_err(
                            "install requires `skills_dir` or an active workspace".into(),
                        ));
                    };
                    let inferred_id = payload
                        .get("skill_id")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            source_path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .map(str::to_owned)
                        })
                        .ok_or_else(|| ks_err("could not infer skill_id".into()))?;
                    if !is_valid_skill_id(&inferred_id) {
                        return Err(ks_err(format!("invalid skill_id {inferred_id:?}")));
                    }
                    let dest = skills_parent.join(&inferred_id);
                    let staging = skills_parent.join(format!(".staging-{inferred_id}"));
                    let _ = std::fs::remove_dir_all(&staging);
                    if source_path.is_file()
                        && source_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                    {
                        let ignored = std::collections::HashSet::new();
                        tofu_knowledge_studio::skills::zip_safe::safe_extract_zip_file(
                            &source_path,
                            &staging,
                            None,
                            &ignored,
                            16 * 1024 * 1024,
                            "Skill package must be a valid zip archive",
                        )
                        .map_err(|e| {
                            let _ = std::fs::remove_dir_all(&staging);
                            ks_err(e.to_string())
                        })?;
                    } else if source_path.is_dir() {
                        copy_dir_recursive_safe(&source_path, &staging).map_err(|e| {
                            let _ = std::fs::remove_dir_all(&staging);
                            ks_err(e)
                        })?;
                    } else {
                        return Err(ks_err(format!(
                            "skill source does not exist or is unsupported: {}",
                            source_path.display()
                        )));
                    }
                    let staged_md = staging.join("SKILL.md");
                    let meta =
                        tofu_knowledge_studio::skills::installer::validate_skill_md(&staged_md)
                            .map_err(|e| {
                                let _ = std::fs::remove_dir_all(&staging);
                                ks_err(format!("invalid skill package: {e}"))
                            })?;
                    let sha =
                        tofu_knowledge_studio::skills::installer::canonical_skill_content_sha256(
                            &staging,
                            16 * 1024 * 1024,
                        )
                        .map_err(|e| {
                            let _ = std::fs::remove_dir_all(&staging);
                            ks_err(e.to_string())
                        })?;
                    if dest.exists() {
                        std::fs::remove_dir_all(&dest).map_err(|e| ks_err(e.to_string()))?;
                    }
                    std::fs::rename(&staging, &dest).map_err(|e| ks_err(e.to_string()))?;
                    let hints =
                        tofu_knowledge_studio::skills::installer::detect_install_hints(&dest);
                    Ok(json!({
                        "ok": true,
                        "action": "install",
                        "id": inferred_id,
                        "skill_root": dest.display().to_string(),
                        "content_sha256": sha,
                        "meta": Value::Object(meta),
                        "install_hints": hints,
                    }))
                }
                "uninstall" | "remove" => {
                    let skill_id = payload
                        .get("skill_id")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| ks_err("uninstall requires `skill_id`".into()))?;
                    if !is_valid_skill_id(skill_id) {
                        return Err(ks_err(format!("invalid skill_id {skill_id:?}")));
                    }
                    let skills_parent = if let Some(raw_dir) = payload
                        .get("skills_dir")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        std::path::PathBuf::from(raw_dir)
                    } else if let Some(ref ws) = workspace_root {
                        ws.join(".agents/skills")
                    } else {
                        return Err(ks_err(
                            "uninstall requires `skills_dir` or an active workspace".into(),
                        ));
                    };
                    let target = skills_parent.join(skill_id);
                    if !target.is_dir() {
                        return Ok(json!({
                            "ok": true,
                            "action": "uninstall",
                            "id": skill_id,
                            "removed": false,
                        }));
                    }
                    std::fs::remove_dir_all(&target).map_err(|e| ks_err(e.to_string()))?;
                    Ok(json!({
                        "ok": true,
                        "action": "uninstall",
                        "id": skill_id,
                        "removed": true,
                    }))
                }
                other => Err(ks_err(format!("unknown skills_manage action {other:?}"))),
            }
        }
        "knowledge_upsert" => {
            let tokens = tofu_knowledge_studio::knowledge::tokenize::op_search_tokens(payload)
                .map_err(|e| ks_err(e.to_string()))?;
            Ok(json!({"ok": true, "tokens": tokens}))
        }
        "translate" => Err(DomainCliError::Remote {
            error_type: "UnsupportedOperation".to_owned(),
            message: "Direct translation requires an active translation route or model turn; local tokenization cannot translate text.".to_owned(),
        }),
        _ => Err(DomainCliError::UnknownOp {
            domain: DomainKind::KnowledgeStudio,
            op: op.to_owned(),
        }),
    }
}

fn dispatch_orchestration(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let defn = payload.get("definition").unwrap_or(payload);
    match op {
        "orchestration_run" | "orchestration_plan" => {
            let (prepared, verdict) =
                tofu_orchestration::validation::prepare_definition(defn, true);
            let plan = prepared
                .as_ref()
                .map(tofu_orchestration::graph::compile_plan);
            let layout = prepared
                .as_ref()
                .map(tofu_orchestration::graph::project_definition_layout);
            Ok(json!({
                "ok": verdict["valid"].as_bool().unwrap_or(false),
                "verdict": verdict,
                "plan": plan,
                "layout": layout,
            }))
        }
        "orchestration_status" => {
            let inspected = tofu_orchestration::validation::inspect_definition(defn, true);
            Ok(json!({"ok": true, "inspection": inspected}))
        }
        _ => Err(DomainCliError::UnknownOp {
            domain: DomainKind::Orchestration,
            op: op.to_owned(),
        }),
    }
}

fn dispatch_browser_domain(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let br_err = |message: String| DomainCliError::Remote {
        error_type: "BrowserDomainError".to_owned(),
        message,
    };
    match op {
        "page_plan" => {
            let method = payload
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| br_err("method is required".into()))?;
            let args = payload.get("args").unwrap_or(payload);
            tofu_browser::page::build_page_command(method, args).map_err(|e| br_err(e.to_string()))
        }
        "validate_frame_state" => {
            let state = payload.get("state").unwrap_or(payload);
            let frame_id = payload.get("frame_id").and_then(Value::as_i64).unwrap_or(0);
            tofu_browser::page::validate_frame_state(state, frame_id)
                .map_err(|e| br_err(e.to_string()))
        }
        _ => Err(DomainCliError::UnknownOp {
            domain: DomainKind::Browser,
            op: op.to_owned(),
        }),
    }
}

/// Thread-safe in-process dispatcher for linked pure-Rust domain tools.
pub struct DomainCliPool {
    closed: AtomicBool,
}

impl DomainCliPool {
    /// Create a new in-process domain tool dispatcher.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
        })
    }

    /// Create a default in-process domain tool dispatcher.
    pub fn discover_default(_data_root: Option<&Path>) -> Arc<Self> {
        Self::new()
    }

    /// Invoke `op` with `payload` for `domain` directly in-process.
    pub fn call(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return Err(DomainCliError::Cancelled);
        }
        dispatch_in_process(domain, op, payload)
    }

    /// Invoke `op` directly in-process, honoring cancellation.
    pub fn call_with_timeout(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        _timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        self.call(domain, op, payload, cancel)
    }

    /// Invoke a domain tool operation and format its output as a [`ToolRun`].
    pub fn run_tool(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        match self.call(domain, op, payload, cancel) {
            Ok(result) => {
                let output = match result {
                    Value::String(s) => s,
                    other => {
                        serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string())
                    }
                };
                ToolRun::Finished {
                    output,
                    is_error: false,
                }
            }
            Err(DomainCliError::Cancelled) => ToolRun::Cancelled { entered: false },
            Err(err) => ToolRun::Finished {
                output: format!("Error invoking {}::{op}: {err}", domain.crate_name()),
                is_error: true,
            },
        }
    }

    /// Mark the dispatcher closed so subsequent calls fail with [`DomainCliError::Cancelled`].
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl Drop for DomainCliPool {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_domains_execute_directly_in_process_and_report_unknown_ops() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();

        for domain in [
            DomainKind::Project,
            DomainKind::Browser,
            DomainKind::ChannelsRouter,
            DomainKind::KnowledgeStudio,
            DomainKind::MediaStudio,
            DomainKind::Paper,
            DomainKind::Research,
            DomainKind::Orchestration,
        ] {
            let res = pool
                .call(domain, "version", &json!({}), &cancel)
                .unwrap_or_else(|err| panic!("{domain:?}::version failed: {err}"));
            assert_eq!(res["crate"], domain.crate_name());
        }

        // Real in-process DAG board snapshot call into `tofu_project::dag_rpc`.
        let board = pool
            .call(
                DomainKind::Project,
                "pd_dag_board_snapshot",
                &json!({"dag_revision": 1, "nodes": {}}),
                &cancel,
            )
            .unwrap();
        assert_eq!(board["dagRevision"], json!(1));
        assert!(board["contextSha256"].is_string());

        // Real in-process autonomy directive call into `tofu_channels_router`.
        let err = pool
            .call(
                DomainKind::ChannelsRouter,
                "router.directive.emit",
                &json!({}),
                &cancel,
            )
            .unwrap_err();
        assert!(matches!(err, DomainCliError::Remote { .. }), "{err:?}");

        // Non-existent op surfaces as typed `UnknownOp`.
        let err = pool
            .call(
                DomainKind::Project,
                "__definitely_unknown_op__",
                &json!({}),
                &cancel,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                DomainCliError::UnknownOp {
                    domain: DomainKind::Project,
                    ..
                }
            ),
            "expected UnknownOp, got {err:?}"
        );

        pool.close();
    }

    #[test]
    fn dispatcher_honors_cancel_and_close() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();

        let cancelled = CancelToken::new();
        cancelled.cancel("test_stop");
        assert_eq!(
            pool.call(DomainKind::Project, "version", &json!({}), &cancelled)
                .unwrap_err(),
            DomainCliError::Cancelled
        );

        pool.close();
        assert_eq!(
            pool.call(DomainKind::Project, "version", &json!({}), &cancel)
                .unwrap_err(),
            DomainCliError::Cancelled
        );
    }

    #[test]
    fn wave8_all_loop_domains_execute_real_pure_rust_ops_in_process() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();

        // MediaStudio: Slides planning + HTML rendering (no longer misrouted to cinema!)
        let plan = pool
            .call(
                DomainKind::MediaStudio,
                "slides_plan",
                &json!({"topic": "ToFu Studio Architecture", "page_count": 8}),
                &cancel,
            )
            .unwrap();
        assert_eq!(plan["ok"], true);
        assert_eq!(plan["page_count"], 8);

        // Paper: BibTeX citation audit + venue registry + identifier check
        let cite_id = pool
            .call(
                DomainKind::Paper,
                "paper_cite",
                &json!({"identifier": "10.1145/3292500.3330701"}),
                &cancel,
            )
            .unwrap();
        assert_eq!(cite_id["kind"], "doi");

        let venues = pool
            .call(
                DomainKind::Paper,
                "paper_review",
                &json!({"action": "venues"}),
                &cancel,
            )
            .unwrap();
        assert!(venues["venues"].as_array().is_some_and(|v| v.len() >= 8));

        // Research: decision + manuscript audit
        let res = pool
            .call(
                DomainKind::Research,
                "research_status",
                &json!({"runs": []}),
                &cancel,
            )
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["contract_version"], "tofu.research-program/v1");

        // KnowledgeStudio: tokenize & skills listing
        let tok = pool
            .call(
                DomainKind::KnowledgeStudio,
                "knowledge_upsert",
                &json!({"text": "TofuDB Rust hybrid search BM25"}),
                &cancel,
            )
            .unwrap();
        assert!(tok.is_object());

        // Orchestration: workflow definition inspection
        let orch = pool
            .call(
                DomainKind::Orchestration,
                "orchestration_status",
                &json!({"nodes": [], "edges": []}),
                &cancel,
            )
            .unwrap();
        assert_eq!(orch["ok"], true);

        // Browser domain planner: SoM overlay & coordinate click planning
        let br = pool
            .call(
                DomainKind::Browser,
                "page_plan",
                &json!({"method": "som_overlay", "args": {"show": true, "max_elements": 40}}),
                &cancel,
            )
            .unwrap();
        assert_eq!(br["command"], "page_som_overlay");
    }

    #[test]
    fn produce_report_and_skills_manage_execute_real_workspace_deliverables() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();
        let scratch =
            std::env::temp_dir().join(format!("tofu-tranche5-domain-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();

        // 1. produce_report writes a real structured Markdown report to workspace.
        let report = pool
            .call(
                DomainKind::Research,
                "produce_report",
                &json!({
                    "workspace": scratch.display().to_string(),
                    "topic": "TofuDB Storage Parity",
                    "depth": "deep",
                    "summary": "Unified pure-Rust context ledger across TofuDB, SQLite, and PostgreSQL.",
                    "sections": [
                        {"heading": "Architecture", "content": "Shared LedgerStore trait inside tofu-compaction."},
                        {"heading": "Verification", "content": "All 8 ledger operations verified end-to-end."}
                    ],
                    "sources": ["docs/STORAGE.md", "docs/CONTEXT_COMPACTION.md"],
                    "findings": ["Zero NATIVE_ONLY_STORAGE_OPERATIONS remain."]
                }),
                &cancel,
            )
            .unwrap();
        assert_eq!(report["ok"], true);
        let report_path = Path::new(report["path"].as_str().unwrap());
        assert!(report_path.is_file(), "report must be written to disk");
        let written = std::fs::read_to_string(report_path).unwrap();
        assert!(written.contains("# TofuDB Storage Parity"));
        assert!(written.contains("## Executive Summary"));
        assert!(written.contains("Shared LedgerStore trait"));
        assert!(written.contains("docs/STORAGE.md"));

        // 2. skills_manage install -> skills_list -> skills_read -> validate -> uninstall.
        let src_skill = scratch.join("source-skill");
        std::fs::create_dir_all(&src_skill).unwrap();
        std::fs::write(
            src_skill.join("SKILL.md"),
            "---\nname: sample-skill\ndescription: A verified local skill.\n---\n# Sample Skill\nRun cargo test.\n",
        )
        .unwrap();

        let installed = pool
            .call(
                DomainKind::KnowledgeStudio,
                "skills_manage",
                &json!({
                    "workspace": scratch.display().to_string(),
                    "action": "install",
                    "skill_id": "sample-skill",
                    "source": src_skill.display().to_string(),
                }),
                &cancel,
            )
            .unwrap();
        assert_eq!(installed["ok"], true);
        assert_eq!(installed["id"], "sample-skill");
        assert!(installed["content_sha256"]
            .as_str()
            .is_some_and(|s| s.len() == 64));

        let listed = pool
            .call(
                DomainKind::KnowledgeStudio,
                "skills_list",
                &json!({"workspace": scratch.display().to_string()}),
                &cancel,
            )
            .unwrap();
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["skills"][0]["id"], "sample-skill");

        let read = pool
            .call(
                DomainKind::KnowledgeStudio,
                "skills_read",
                &json!({
                    "workspace": scratch.display().to_string(),
                    "path": ".agents/skills/sample-skill"
                }),
                &cancel,
            )
            .unwrap();
        assert!(read["body"].as_str().unwrap().contains("Run cargo test."));

        let removed = pool
            .call(
                DomainKind::KnowledgeStudio,
                "skills_manage",
                &json!({
                    "workspace": scratch.display().to_string(),
                    "action": "uninstall",
                    "skill_id": "sample-skill",
                }),
                &cancel,
            )
            .unwrap();
        assert_eq!(removed["removed"], true);
        let listed_after = pool
            .call(
                DomainKind::KnowledgeStudio,
                "skills_list",
                &json!({"workspace": scratch.display().to_string()}),
                &cancel,
            )
            .unwrap();
        assert_eq!(listed_after["count"], 0);

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
