//! Direct in-process dispatcher for pure-Rust domain tools.
//!
//! All domain tools routed from [`super::registry`] execute directly in-process
//! against typed Rust functions in the linked domain crates (`tofu-project`,
//! `tofu-channels-router`, etc.) with zero subprocess spawning and zero JSON-lines
//! RPC daemon bridges.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::fs_ops::resolve_confined_path;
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

fn timeout_error(domain: DomainKind, op: &str, timeout: Duration) -> DomainCliError {
    DomainCliError::Remote {
        error_type: "Timeout".to_owned(),
        message: format!(
            "domain tool {}::{op} timed out after {}ms",
            domain.crate_name(),
            timeout.as_millis()
        ),
    }
}

pub(super) fn run_domain_command(
    cmd: &mut Command,
    cancel: &CancelToken,
    deadline: Option<Instant>,
) -> std::io::Result<std::process::Output> {
    use super::command::{COMMAND_POLL_MS, REAP_GRACE_MS};
    use super::command_background::{
        read_pipe_bounded_and_drain, wait_child_for_reap_grace, JoinableTask,
        PIPE_CAPTURE_MAX_BYTES,
    };

    if cancel.is_cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "domain command cancelled",
        ));
    }
    if deadline.is_some_and(|at| Instant::now() >= at) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "domain command timed out",
        ));
    }
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let stdout_task = child.stdout.take().map(|out| {
        JoinableTask::spawn(move || read_pipe_bounded_and_drain(out, PIPE_CAPTURE_MAX_BYTES))
    });
    let stderr_task = child.stderr.take().map(|err| {
        JoinableTask::spawn(move || read_pipe_bounded_and_drain(err, PIPE_CAPTURE_MAX_BYTES))
    });
    let reap_grace = Duration::from_millis(REAP_GRACE_MS);
    let poll = Duration::from_millis(COMMAND_POLL_MS);
    let status_res = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = wait_child_for_reap_grace(&mut child, "domain_cli");
            break Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "domain command cancelled",
            ));
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            let _ = child.kill();
            let _ = wait_child_for_reap_grace(&mut child, "domain_cli");
            break Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "domain command timed out",
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let wait = deadline
                    .map(|at| at.saturating_duration_since(Instant::now()).min(poll))
                    .unwrap_or(poll);
                thread::sleep(wait);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = wait_child_for_reap_grace(&mut child, "domain_cli");
                break Err(err);
            }
        }
    };
    match status_res {
        Ok(status) => {
            let drain_deadline = deadline.map(|at| at.max(Instant::now() + reap_grace));
            let stdout = stdout_task
                .and_then(|t| {
                    t.join_with_cancel_or_deadline(
                        drain_deadline,
                        reap_grace,
                        cancel,
                        "domain_cli",
                        "stdout",
                    )
                })
                .unwrap_or_default();
            let stderr = stderr_task
                .and_then(|t| {
                    t.join_with_cancel_or_deadline(
                        drain_deadline,
                        reap_grace,
                        cancel,
                        "domain_cli",
                        "stderr",
                    )
                })
                .unwrap_or_default();
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(err) => {
            let join_deadline = Instant::now() + reap_grace;
            if let Some(t) = stdout_task {
                let _ = t.join_until(join_deadline, "domain_cli", "stdout");
            }
            if let Some(t) = stderr_task {
                let _ = t.join_until(join_deadline, "domain_cli", "stderr");
            }
            Err(err)
        }
    }
}

pub(in crate::engine) fn create_private_temp_dir_in(
    parent: &Path,
    prefix: &str,
) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix).rand_bytes(16);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

pub(in crate::engine) fn create_private_temp_dir(
    prefix: &str,
) -> std::io::Result<tempfile::TempDir> {
    create_private_temp_dir_in(&std::env::temp_dir(), prefix)
}

fn create_skill_zip_staging_dir() -> std::io::Result<tempfile::TempDir> {
    create_private_temp_dir("tofu-skill-zip-")
}

fn dispatch_in_process(
    domain: DomainKind,
    op: &str,
    payload: &Value,
    cancel: &CancelToken,
    deadline: Option<Instant>,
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
        DomainKind::MediaStudio => dispatch_media_studio(op, payload, cancel, deadline),
        DomainKind::Paper => super::paper_domain::dispatch_paper(op, payload),
        DomainKind::Research => dispatch_research(op, payload),
        DomainKind::KnowledgeStudio => dispatch_knowledge_studio(op, payload),
        DomainKind::Orchestration => dispatch_orchestration(op, payload),
        DomainKind::Browser => dispatch_browser_domain(op, payload),
    }
}

fn safe_task_segment(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return None;
    }
    Some(trimmed)
}

fn resolve_slide_deck_path(payload: &Value) -> Result<PathBuf, DomainCliError> {
    let media_err = |message: String| DomainCliError::Remote {
        error_type: "MediaStudioError".to_owned(),
        message,
    };
    if let Some(raw) = payload
        .get("path")
        .or_else(|| payload.get("pptx_path"))
        .or_else(|| payload.get("source_path"))
        .or_else(|| payload.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
            return resolve_confined_path(Path::new(ws), raw).map_err(media_err);
        }
        return Ok(PathBuf::from(raw));
    }
    if let Some(tid) = payload
        .get("task_id")
        .and_then(Value::as_str)
        .and_then(safe_task_segment)
    {
        let ws = payload
            .get("workspace")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| media_err("workspace is required to resolve slides task_id".into()))?;
        let base = ws.join(".tofu").join("slides").join(tid);
        for candidate in ["deck.pptx", "deck.pptd.json", "slides.pptx"] {
            let p = base.join(candidate);
            if p.is_file() {
                return Ok(p);
            }
        }
        return Err(media_err(format!(
            "slide deck for task_id '{tid}' not found under {}; pass explicit 'path'",
            base.display()
        )));
    }
    Err(media_err(
        "slide edit requires 'path' (to .pptx or .pptd.json) or 'task_id'".into(),
    ))
}

fn slide_versions_dir(sidecar_path: &Path) -> PathBuf {
    let parent = sidecar_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = sidecar_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("deck.pptd.json");
    let clean = stem.strip_suffix(".pptd.json").unwrap_or(stem);
    parent.join(format!(".{clean}.versions"))
}

fn read_slide_versions(sidecar_path: &Path) -> Vec<Value> {
    let dir = slide_versions_dir(sidecar_path);
    let idx = dir.join("versions.json");
    let Ok(raw) = std::fs::read_to_string(&idx) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<Value>>(&raw).unwrap_or_default()
}

fn snapshot_slide_deck(sidecar_path: &Path, reason: &str) -> Result<Vec<Value>, String> {
    if !sidecar_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read(sidecar_path)
        .map_err(|e| format!("failed to read sidecar for snapshot: {e}"))?;
    let dir = slide_versions_dir(sidecar_path);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed creating versions dir {}: {e}", dir.display()))?;
    let mut versions = read_slide_versions(sidecar_path);
    let next_ver = versions
        .iter()
        .filter_map(|v| v.get("version").and_then(Value::as_u64))
        .max()
        .unwrap_or(0)
        + 1;
    let snap_name = format!("v{next_ver}.pptd.json");
    std::fs::write(dir.join(&snap_name), &raw)
        .map_err(|e| format!("failed writing slide snapshot {snap_name}: {e}"))?;
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    versions.insert(
        0,
        json!({
            "version": next_ver,
            "file": snap_name,
            "reason": reason,
            "timestamp_ms": ts_ms,
        }),
    );
    std::fs::write(
        dir.join("versions.json"),
        serde_json::to_vec_pretty(&versions).unwrap_or_default(),
    )
    .map_err(|e| format!("failed updating versions.json: {e}"))?;
    Ok(versions)
}

fn load_sidecar_deck_json(sidecar_path: &Path) -> Result<Value, String> {
    let raw = std::fs::read_to_string(sidecar_path).map_err(|e| {
        format!(
            "editable deck source not found at '{}': {e}",
            sidecar_path.display()
        )
    })?;
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid .pptd.json sidecar: {e}"))?;
    Ok(parsed
        .get("deck")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(parsed))
}

fn export_deck_and_sidecar_direct(
    pptx_path: &Path,
    sidecar_path: &Path,
    deck: &Value,
) -> Result<(Value, Value), String> {
    let export_payload = json!({
        "out_path": pptx_path.to_string_lossy(),
        "deck": deck,
        "transition": deck.get("transition").and_then(Value::as_str).unwrap_or("fade"),
    });
    let export_res = tofu_media_studio::slides::export_pptx::write_pptx_package(&export_payload)
        .map_err(|e| e.to_string())?;
    let expected = deck.get("pages").and_then(Value::as_array).map(Vec::len);
    let qa = tofu_media_studio::slides::pptx_qa::inspect_pptx_package(
        &pptx_path.to_string_lossy(),
        expected,
    );
    let sidecar_doc = json!({
        "contract_version": "tofu.pptd/v1",
        "pptx_path": pptx_path.to_string_lossy(),
        "deck": deck,
        "pptx_qa": qa,
    });
    let tmp = sidecar_path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&sidecar_doc).unwrap_or_default(),
    )
    .map_err(|e| format!("failed writing sidecar: {e}"))?;
    std::fs::rename(&tmp, sidecar_path).map_err(|e| format!("failed committing sidecar: {e}"))?;
    Ok((export_res, qa))
}

fn extract_page_texts(page: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(title) = page
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.push(title.to_owned());
    }
    if let Some(elements) = page.get("elements").and_then(Value::as_array) {
        for el in elements {
            if let Some(txt) = el
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                out.push(txt.to_owned());
            }
        }
    }
    out
}

fn normalize_motion_scene_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(num) = trimmed.parse::<u64>() {
        format!("scene-{num:03}")
    } else {
        trimmed.to_owned()
    }
}

fn resolve_motion_job_dir(payload: &Value) -> Result<PathBuf, DomainCliError> {
    let media_err = |message: String| DomainCliError::Remote {
        error_type: "MediaStudioError".to_owned(),
        message,
    };
    if let Some(raw) = payload
        .get("job_dir")
        .or_else(|| payload.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
            return resolve_confined_path(Path::new(ws), raw).map_err(media_err);
        }
        return Ok(PathBuf::from(raw));
    }
    let tid = payload
        .get("task_id")
        .and_then(Value::as_str)
        .and_then(safe_task_segment)
        .ok_or_else(|| media_err("valid 'task_id' or 'job_dir' is required".into()))?;
    let ws = payload
        .get("workspace")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| media_err("workspace is required to resolve video task_id".into()))?;
    Ok(ws.join(".tofu").join("motion_video").join(tid))
}

fn dispatch_media_studio(
    op: &str,
    payload: &Value,
    cancel: &CancelToken,
    deadline: Option<Instant>,
) -> Result<Value, DomainCliError> {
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
            let deck_path = resolve_slide_deck_path(payload)?;
            let sidecar =
                tofu_media_studio::slides::deck_composer::sidecar_path_for_pptx(&deck_path);
            let versions = snapshot_slide_deck(&sidecar, "patch_slides").map_err(media_err)?;
            let mut normalized = payload.clone();
            if let Some(obj) = normalized.as_object_mut() {
                obj.insert("path".into(), json!(deck_path.to_string_lossy()));
            }
            let mut res =
                tofu_media_studio::slides::deck_composer::patch_deck_from_payload(&normalized)
                    .map_err(|e| media_err(e.to_string()))?;
            if let Some(obj) = res.as_object_mut() {
                obj.insert("versions".into(), Value::Array(versions));
            }
            Ok(res)
        }
        "restyle_slides" => {
            // Inline manifest mode backed directly by `slides::theme_ops` when an inline
            // manifest is supplied without a disk deck path.
            if payload.get("manifest").is_some() && payload.get("path").is_none() {
                let manifest = &payload["manifest"];
                let preset_name = payload
                    .get("theme_preset")
                    .or_else(|| payload.get("theme_id"))
                    .or_else(|| payload.get("preset"))
                    .and_then(Value::as_str);
                let theme_tokens = match preset_name {
                    Some(name) if !name.trim().is_empty() => {
                        let found = tofu_media_studio::slides::theme_ops::find_theme_preset(name)
                            .ok_or_else(|| {
                            let avail: Vec<String> =
                                tofu_media_studio::slides::theme_ops::list_theme_presets()
                                    .iter()
                                    .filter_map(|t| t["id"].as_str().map(str::to_owned))
                                    .collect();
                            media_err(format!(
                                "unknown theme_id '{name}'; available: {}",
                                avail.join(", ")
                            ))
                        })?;
                        Some(tofu_media_studio::slides::theme_ops::preset_to_theme_tokens(found))
                    }
                    _ => None,
                };
                let colors = payload.get("colors").and_then(Value::as_object);
                let fonts = payload.get("fonts").and_then(Value::as_object);
                let mut errors = Vec::new();
                if let Some(c) = colors {
                    errors.extend(
                        tofu_media_studio::slides::theme_ops::validate_palette_colors(
                            Some(&Value::Object(c.clone())),
                            true,
                        ),
                    );
                }
                if let Some(f) = fonts {
                    errors.extend(tofu_media_studio::slides::theme_ops::validate_font_roles(
                        Some(&Value::Object(f.clone())),
                        true,
                    ));
                }
                if !errors.is_empty() {
                    return Err(media_err(errors.join("; ")));
                }
                let updated = tofu_media_studio::slides::theme_ops::apply_manifest_theme_mutation(
                    manifest,
                    theme_tokens.as_ref(),
                    colors,
                    fonts,
                );
                return Ok(json!({
                    "ok": true,
                    "manifest": updated,
                    "theme_preset": preset_name,
                }));
            }

            let deck_path = resolve_slide_deck_path(payload)?;
            let sidecar =
                tofu_media_studio::slides::deck_composer::sidecar_path_for_pptx(&deck_path);
            let versions = snapshot_slide_deck(&sidecar, "restyle_slides").map_err(media_err)?;
            let mut normalized = payload.clone();
            if let Some(obj) = normalized.as_object_mut() {
                obj.insert("path".into(), json!(deck_path.to_string_lossy()));
                if obj.get("theme_preset").is_none() {
                    if let Some(tid) = obj.get("theme_id").cloned() {
                        obj.insert("theme_preset".into(), tid);
                    }
                }
            }
            let mut res =
                tofu_media_studio::slides::deck_composer::restyle_deck_from_payload(&normalized)
                    .map_err(|e| media_err(e.to_string()))?;
            if let Some(obj) = res.as_object_mut() {
                obj.insert("versions".into(), Value::Array(versions));
            }
            Ok(res)
        }
        "edit_slides" => {
            let instruction = payload
                .get("instruction")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    media_err("edit_slides requires a non-empty 'instruction'".into())
                })?;
            let deck_path = resolve_slide_deck_path(payload)?;
            let pptx_path =
                tofu_media_studio::slides::deck_composer::pptx_path_for_deck(&deck_path);
            let sidecar_path =
                tofu_media_studio::slides::deck_composer::sidecar_path_for_pptx(&deck_path);
            let mut deck = load_sidecar_deck_json(&sidecar_path).map_err(media_err)?;
            let total_pages = deck
                .get("pages")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if total_pages == 0 {
                return Err(media_err("slide deck has no pages".into()));
            }
            if payload.get("page").is_some() && payload.get("pages").is_some() {
                return Err(media_err(
                    "edit_slides 'page' and 'pages' are mutually exclusive".into(),
                ));
            }
            let target_pages: Vec<usize> =
                if let Some(arr) = payload.get("pages").and_then(Value::as_array) {
                    if arr.is_empty() || arr.len() > 8 {
                        return Err(media_err(
                            "edit_slides 'pages' must contain 1..=8 page numbers".into(),
                        ));
                    }
                    let mut out = Vec::with_capacity(arr.len());
                    for v in arr {
                        let p = v
                            .as_u64()
                            .map(|n| n as usize)
                            .filter(|&n| n >= 1 && n <= total_pages)
                            .ok_or_else(|| {
                                media_err(format!("page {v} out of range (1..={total_pages})"))
                            })?;
                        out.push(p);
                    }
                    out
                } else {
                    let p = payload
                        .get("page")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(1);
                    if p == 0 || p > total_pages {
                        return Err(media_err(format!(
                            "page {p} out of range (1..={total_pages})"
                        )));
                    }
                    vec![p]
                };

            let first_idx = target_pages[0] - 1;
            let page_texts = extract_page_texts(&deck["pages"][first_idx]);
            let review_ctx_str = tofu_media_studio::slides::review_context::build_review_context(
                &deck,
                Some(first_idx as i64),
                instruction,
                None,
                Some(&page_texts),
            );
            let review_ctx: Value =
                serde_json::from_str(&review_ctx_str).unwrap_or_else(|_| json!(review_ctx_str));

            let has_ops = payload
                .get("ops")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let has_slide = payload.get("slide").is_some_and(Value::is_object);
            let has_field_override = payload.get("title").is_some()
                || payload.get("notes").is_some()
                || payload.get("theme_preset").is_some()
                || payload.get("theme_id").is_some()
                || payload.get("colors").is_some()
                || payload.get("fonts").is_some();

            if !has_ops && !has_slide && !has_field_override {
                let elements: Vec<Value> = deck["pages"][first_idx]
                    .get("elements")
                    .and_then(Value::as_array)
                    .map(|els| {
                        els.iter()
                            .map(|e| {
                                json!({
                                    "id": e.get("id").or_else(|| e.get("elementId")),
                                    "role": e.get("role"),
                                    "type": e.get("elementType"),
                                    "text": e.get("text"),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                return Err(media_err(format!(
                    "edit_slides in-process requires explicit 'ops', 'slide', 'title', 'notes', or theme overrides alongside 'instruction' (or use patch_slides with element targets); target_pages={target_pages:?}, elements={}, review_context={review_ctx}",
                    Value::Array(elements)
                )));
            }

            let versions = snapshot_slide_deck(&sidecar_path, "edit_slides").map_err(media_err)?;
            let deck_root = deck
                .get("root")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut all_changes: Vec<Value> = Vec::new();

            // Optional theme restyle via `slides::theme_ops`
            let preset_name = payload
                .get("theme_preset")
                .or_else(|| payload.get("theme_id"))
                .and_then(Value::as_str);
            let colors = payload.get("colors").and_then(Value::as_object);
            let fonts = payload.get("fonts").and_then(Value::as_object);
            if preset_name.is_some() || colors.is_some() || fonts.is_some() {
                let tokens = match preset_name {
                    Some(n) => Some(
                        tofu_media_studio::slides::theme_ops::preset_to_theme_tokens(
                            tofu_media_studio::slides::theme_ops::find_theme_preset(n)
                                .ok_or_else(|| media_err(format!("unknown theme_preset '{n}'")))?,
                        ),
                    ),
                    None => None,
                };
                if let Some(c) = colors {
                    let errs = tofu_media_studio::slides::theme_ops::validate_palette_colors(
                        Some(&Value::Object(c.clone())),
                        true,
                    );
                    if !errs.is_empty() {
                        return Err(media_err(errs.join("; ")));
                    }
                }
                if let Some(f) = fonts {
                    let errs = tofu_media_studio::slides::theme_ops::validate_font_roles(
                        Some(&Value::Object(f.clone())),
                        true,
                    );
                    if !errs.is_empty() {
                        return Err(media_err(errs.join("; ")));
                    }
                }
                deck = tofu_media_studio::slides::theme_ops::apply_manifest_theme_mutation(
                    &deck,
                    tokens.as_ref(),
                    colors,
                    fonts,
                );
                if let Some(n) = preset_name {
                    if let Some(obj) = deck.as_object_mut() {
                        obj.insert("theme_preset".into(), json!(n));
                    }
                }
                all_changes.push(json!({"op": "restyle", "theme_preset": preset_name}));
            }

            for &page_num in &target_pages {
                let idx = page_num - 1;
                let mut page = deck["pages"][idx].clone();
                if let Some(replacement_slide) = payload.get("slide").and_then(Value::as_object) {
                    if let Some(obj) = page.as_object_mut() {
                        for (k, v) in replacement_slide {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                    all_changes.push(json!({"op": "replace_slide", "page": page_num}));
                }
                if let Some(ops) = payload.get("ops").and_then(Value::as_array) {
                    let res = tofu_media_studio::slides::patch::apply_ops(&deck_root, &page, ops);
                    let errs = res
                        .get("errors")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if !errs.is_empty() {
                        return Err(media_err(format!(
                            "edit_slides patch validation failed on page {page_num}: {}",
                            Value::Array(errs)
                        )));
                    }
                    page = res
                        .get("raw")
                        .or_else(|| res.get("data"))
                        .cloned()
                        .unwrap_or(page);
                    if let Some(ch) = res.get("changes").and_then(Value::as_array) {
                        all_changes.extend(ch.iter().cloned());
                    }
                }
                if let Some(new_title) = payload.get("title").and_then(Value::as_str) {
                    if let Some(obj) = page.as_object_mut() {
                        obj.insert("title".into(), json!(new_title));
                    }
                    if let Some(elements) = page.get_mut("elements").and_then(Value::as_array_mut) {
                        if let Some(title_el) = elements.iter_mut().find(|e| {
                            e.get("role").and_then(Value::as_str) == Some("title")
                                || e.get("id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|id| id.contains("title"))
                        }) {
                            if let Some(el_obj) = title_el.as_object_mut() {
                                el_obj.insert("text".into(), json!(new_title));
                            }
                        }
                    }
                    all_changes
                        .push(json!({"op": "set_title", "page": page_num, "after": new_title}));
                }
                if let Some(new_notes) = payload.get("notes").and_then(Value::as_str) {
                    if let Some(obj) = page.as_object_mut() {
                        obj.insert("notes".into(), json!(new_notes));
                    }
                    all_changes.push(json!({"op": "set_notes", "page": page_num}));
                }
                deck["pages"][idx] = page;
            }

            let (export_res, qa) = export_deck_and_sidecar_direct(&pptx_path, &sidecar_path, &deck)
                .map_err(media_err)?;
            Ok(json!({
                "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
                "applied": true,
                "instruction": instruction,
                "edited_pages": target_pages,
                "changes": all_changes,
                "versions": versions,
                "pptx_path": pptx_path.to_string_lossy(),
                "source_path": sidecar_path.to_string_lossy(),
                "pptx_qa": qa,
                "review_context": review_ctx,
                "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
            }))
        }
        "revert_slides" => {
            let deck_path = resolve_slide_deck_path(payload)?;
            let action = payload
                .get("history_action")
                .or_else(|| payload.get("action"))
                .and_then(Value::as_str);
            let restore_version = payload
                .get("restore_version")
                .or_else(|| payload.get("version"))
                .and_then(Value::as_u64);

            // Support undo/redo history navigation via deck_composer's durable .pptd.history/ stack
            // when history_action/action is specified without a version, or when no local edit snapshot matches.
            if action.is_some() && restore_version.is_none() {
                return tofu_media_studio::slides::deck_composer::navigate_deck_history(
                    &deck_path, action, None,
                )
                .map_err(|e| media_err(e.to_string()));
            }
            let pptx_path =
                tofu_media_studio::slides::deck_composer::pptx_path_for_deck(&deck_path);
            let sidecar_path =
                tofu_media_studio::slides::deck_composer::sidecar_path_for_pptx(&deck_path);
            let existing_versions = read_slide_versions(&sidecar_path);
            if let Some(version) = restore_version.filter(|&v| v >= 1) {
                if let Some(target_entry) = existing_versions
                    .iter()
                    .find(|row| row.get("version").and_then(Value::as_u64) == Some(version))
                    .cloned()
                {
                    let snap_file = target_entry["file"].as_str().ok_or_else(|| {
                        media_err("corrupt version entry missing file name".into())
                    })?;
                    let snap_path = slide_versions_dir(&sidecar_path).join(snap_file);
                    let restored_deck = load_sidecar_deck_json(&snap_path).map_err(media_err)?;
                    // Preserve current state so caller can bounce between versions.
                    let versions =
                        snapshot_slide_deck(&sidecar_path, "pre_revert").map_err(media_err)?;
                    let (export_res, qa) =
                        export_deck_and_sidecar_direct(&pptx_path, &sidecar_path, &restored_deck)
                            .map_err(media_err)?;
                    return Ok(json!({
                        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
                        "restored_version": version,
                        "versions": versions,
                        "pptx_path": pptx_path.to_string_lossy(),
                        "source_path": sidecar_path.to_string_lossy(),
                        "theme_preset": restored_deck.get("theme_preset").cloned().unwrap_or(Value::Null),
                        "pptx_qa": qa,
                        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
                    }));
                }
                if let Ok(nav) = tofu_media_studio::slides::deck_composer::navigate_deck_history(
                    &deck_path,
                    None,
                    Some(version),
                ) {
                    if nav.get("ok").and_then(Value::as_bool) == Some(true) {
                        return Ok(nav);
                    }
                }
                let avail: Vec<u64> = existing_versions
                    .iter()
                    .filter_map(|r| r.get("version").and_then(Value::as_u64))
                    .collect();
                return Err(media_err(format!(
                    "slide snapshot version {version} not found; available versions: {avail:?}"
                )));
            }
            // Default: undo via deck_composer history stack.
            tofu_media_studio::slides::deck_composer::navigate_deck_history(
                &deck_path,
                Some("undo"),
                None,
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
                    let page_index = payload
                        .get("page")
                        .and_then(Value::as_i64)
                        .filter(|&p| p >= 1)
                        .map(|p| p - 1);
                    let request_hint = payload
                        .get("request")
                        .and_then(Value::as_str)
                        .unwrap_or("Inspect slide deck quality and fidelity");
                    let page_texts = page_index.and_then(|idx| {
                        manifest
                            .get("pages")
                            .and_then(Value::as_array)
                            .and_then(|pages| pages.get(idx as usize))
                            .map(extract_page_texts)
                    });
                    let review_ctx_str =
                        tofu_media_studio::slides::review_context::build_review_context(
                            &manifest,
                            page_index,
                            request_hint,
                            None,
                            page_texts.as_deref(),
                        );
                    let review_ctx: Value = serde_json::from_str(&review_ctx_str)
                        .unwrap_or_else(|_| json!(review_ctx_str));
                    if let Some(obj) = qa.as_object_mut() {
                        obj.insert("path".into(), json!(pptx_path));
                        obj.insert("pptx_path".into(), json!(pptx_path));
                        obj.insert("editable".into(), manifest["editable"].clone());
                        obj.insert("theme_preset".into(), manifest["theme_preset"].clone());
                        obj.insert("theme_colors".into(), manifest["theme_colors"].clone());
                        obj.insert("review_context".into(), review_ctx);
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
                let review_ctx = payload.get("outline").map(|outline| {
                    let s = tofu_media_studio::slides::review_context::build_review_context(
                        outline,
                        Some(0),
                        payload.get("request").and_then(Value::as_str).unwrap_or(""),
                        None,
                        None,
                    );
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!(s))
                });
                Ok(json!({
                    "ok": findings.is_empty(),
                    "findings": findings,
                    "review_context": review_ctx,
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
        "edit_video" => {
            let workdir = resolve_motion_job_dir(payload)?;
            let owner = payload
                .get("owner_user_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let edit_op = payload
                .get("op")
                .and_then(Value::as_str)
                .unwrap_or("rewrite");
            let attempt_id = payload
                .get("task_id")
                .and_then(Value::as_str)
                .and_then(safe_task_segment)
                .unwrap_or("edit");
            let ffmpeg = tofu_media_studio::motion::cinema::resolve_binary(
                None,
                "TOFU_FFMPEG_PATH",
                "ffmpeg",
            )
            .unwrap_or_else(|| PathBuf::from("ffmpeg"));
            let ffprobe = tofu_media_studio::motion::cinema::resolve_binary(
                None,
                "TOFU_FFPROBE_PATH",
                "ffprobe",
            )
            .unwrap_or_else(|| PathBuf::from("ffprobe"));
            let hyperframes = tofu_media_studio::motion::cinema::resolve_binary(
                None,
                "TOFU_HYPERFRAMES_PATH",
                "hyperframes",
            )
            .unwrap_or_else(|| PathBuf::from("hyperframes"));

            let map_motion_err = |e: std::io::Error| {
                if e.kind() == std::io::ErrorKind::Interrupted || cancel.is_cancelled() {
                    DomainCliError::Cancelled
                } else {
                    media_err(e.to_string())
                }
            };
            let mut run_cmd = |cmd: &mut Command| run_domain_command(cmd, cancel, deadline);

            match edit_op {
                "set_subtitle_style" => {
                    let overrides = payload
                        .get("style")
                        .filter(|v| v.is_object())
                        .ok_or_else(|| {
                            media_err(
                                "edit_video(op='set_subtitle_style') requires a 'style' object"
                                    .into(),
                            )
                        })?;
                    tofu_media_studio::motion::subtitle_revision::admit_subtitle_revision(
                        &workdir, owner, overrides,
                    )
                    .map_err(|e| media_err(e.to_string()))?;
                    let cand_dir =
                        workdir.join(format!(".subtitle-edit-{}", std::process::id()));
                    let req = tofu_media_studio::motion::subtitle_revision::SubtitleRevisionRequest {
                        workdir: &workdir,
                        candidate_dir: &cand_dir,
                        task_id: attempt_id,
                        owner_user_id: owner,
                        overrides,
                        font_name: overrides
                            .get("font_name")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        ffmpeg: &ffmpeg,
                        ffprobe: &ffprobe,
                    };
                    let published =
                        tofu_media_studio::motion::subtitle_revision::revise_subtitles(
                            &req,
                            &mut run_cmd,
                            || cancel.is_cancelled(),
                        )
                        .map_err(map_motion_err)?;
                    Ok(json!({
                        "ok": true,
                        "op": "set_subtitle_style",
                        "workdir": workdir.to_string_lossy(),
                        "media": published.media.to_string_lossy(),
                        "style": published.style.to_string_lossy(),
                        "duration_s": published.duration,
                    }))
                }
                "set_narration" => {
                    let scene_raw = payload
                        .get("scene")
                        .and_then(Value::as_str)
                        .ok_or_else(|| media_err("edit_video requires 'scene'".into()))?;
                    let scene_id = normalize_motion_scene_id(scene_raw);
                    let new_text = payload
                        .get("instruction")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            media_err(
                                "edit_video(op='set_narration') requires new narration text in 'instruction'"
                                    .into(),
                            )
                        })?;
                    let pre_wav: Option<Vec<u8>> = if let Some(wav_rel) =
                        payload.get("audio_path").and_then(Value::as_str)
                    {
                        let p = if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
                            resolve_confined_path(Path::new(ws), wav_rel).map_err(media_err)?
                        } else {
                            PathBuf::from(wav_rel)
                        };
                        Some(std::fs::read(&p).map_err(|e| {
                            media_err(format!("failed reading audio_path {}: {e}", p.display()))
                        })?)
                    } else {
                        None
                    };
                    let req = tofu_media_studio::motion::narration_revision::NarrationRevision {
                        job: &workdir,
                        task: attempt_id,
                        owner,
                        scene: &scene_id,
                        text: new_text,
                        ffmpeg: &ffmpeg,
                        ffprobe: &ffprobe,
                    };
                    let duration =
                        tofu_media_studio::motion::narration_revision::revise_narration(
                            &req,
                            &mut run_cmd,
                            &mut |_manifest, _text| Ok(pre_wav.clone()),
                            || !cancel.is_cancelled(),
                        )
                        .map_err(map_motion_err)?;
                    Ok(json!({
                        "ok": true,
                        "op": "set_narration",
                        "scene": scene_id,
                        "duration_s": duration,
                    }))
                }
                "swap_asset" => {
                    let scene_raw = payload
                        .get("scene")
                        .and_then(Value::as_str)
                        .ok_or_else(|| media_err("edit_video requires 'scene'".into()))?;
                    let scene_id = normalize_motion_scene_id(scene_raw);
                    let target = payload.get("target").and_then(Value::as_str);
                    let asset_target =
                        tofu_media_studio::motion::scene_revision::scene_asset_target(
                            &workdir, owner, &scene_id, target,
                        )
                        .map_err(|e| media_err(e.to_string()))?;
                    let Some(asset_rel) = payload.get("asset_path").and_then(Value::as_str) else {
                        return Err(media_err(format!(
                            "edit_video(op='swap_asset') validated target '{}' (video={}), but requires confined 'asset_path' bytes to commit swap",
                            asset_target.reference, asset_target.video
                        )));
                    };
                    let asset_file =
                        if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
                            resolve_confined_path(Path::new(ws), asset_rel).map_err(media_err)?
                        } else {
                            PathBuf::from(asset_rel)
                        };
                    let bytes = std::fs::read(&asset_file)
                        .map_err(|e| media_err(format!("failed reading asset_path: {e}")))?;
                    let suffix = asset_file
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| format!(".{e}"))
                        .unwrap_or_else(|| ".png".to_owned());
                    let scene_asset = tofu_media_studio::motion::scene_revision::SceneAsset {
                        reference: asset_target.reference,
                        query: payload
                            .get("instruction")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        bytes,
                        suffix,
                        attribution: payload
                            .get("attribution")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    };
                    let req = tofu_media_studio::motion::scene_revision::SceneRevisionRequest {
                        workdir: &workdir,
                        attempt_id,
                        owner_user_id: owner,
                        scene_id: &scene_id,
                        change: tofu_media_studio::motion::scene_revision::SceneChange::SwapAsset(
                            &scene_asset,
                        ),
                        hyperframes: &hyperframes,
                        ffmpeg: &ffmpeg,
                        ffprobe: &ffprobe,
                        subtitle_font: "",
                    };
                    let revised = tofu_media_studio::motion::scene_revision::revise_scene(
                        &req,
                        &mut run_cmd,
                        &mut |_| Err(std::io::Error::other("author unused for swap_asset")),
                        || cancel.is_cancelled(),
                    )
                    .map_err(map_motion_err)?;
                    Ok(json!({
                        "ok": revised.applied,
                        "op": "swap_asset",
                        "scene": scene_id,
                        "path": revised.path.to_string_lossy(),
                        "duration_s": revised.duration,
                        "version": revised.version,
                    }))
                }
                "rewrite" => {
                    let scene_raw = payload
                        .get("scene")
                        .and_then(Value::as_str)
                        .ok_or_else(|| media_err("edit_video requires 'scene'".into()))?;
                    let instruction = payload
                        .get("instruction")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| media_err("edit_video requires 'instruction'".into()))?;
                    let scene_id = normalize_motion_scene_id(scene_raw);
                    let model = tofu_media_studio::motion::scene_revision::admit_scene_revision(
                        &workdir,
                        owner,
                        &scene_id,
                        tofu_media_studio::motion::scene_revision::SceneChange::Rewrite(instruction),
                    )
                    .map_err(|e| media_err(e.to_string()))?;
                    let Some(new_html) = payload.get("html").and_then(Value::as_str) else {
                        return Err(media_err(format!(
                            "edit_video(op='rewrite') admitted scene '{scene_id}' (model={model:?}), but direct in-process rewrite requires authored replacement 'html' composition"
                        )));
                    };
                    let req = tofu_media_studio::motion::scene_revision::SceneRevisionRequest {
                        workdir: &workdir,
                        attempt_id,
                        owner_user_id: owner,
                        scene_id: &scene_id,
                        change: tofu_media_studio::motion::scene_revision::SceneChange::Rewrite(
                            instruction,
                        ),
                        hyperframes: &hyperframes,
                        ffmpeg: &ffmpeg,
                        ffprobe: &ffprobe,
                        subtitle_font: "",
                    };
                    let revised = tofu_media_studio::motion::scene_revision::revise_scene(
                        &req,
                        &mut run_cmd,
                        &mut |_input| Ok(new_html.to_owned()),
                        || cancel.is_cancelled(),
                    )
                    .map_err(map_motion_err)?;
                    Ok(json!({
                        "ok": revised.applied,
                        "op": "rewrite",
                        "scene": scene_id,
                        "path": revised.path.to_string_lossy(),
                        "duration_s": revised.duration,
                        "version": revised.version,
                    }))
                }
                other => Err(media_err(format!(
                    "unsupported edit_video op '{other}'; expected rewrite, set_narration, set_subtitle_style, or swap_asset"
                ))),
            }
        }
        "revert_video" => {
            let workdir = resolve_motion_job_dir(payload)?;
            let owner = payload
                .get("owner_user_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let scene_raw = payload
                .get("scene")
                .and_then(Value::as_str)
                .ok_or_else(|| media_err("revert_video requires 'scene'".into()))?;
            let version = payload
                .get("version")
                .and_then(Value::as_u64)
                .filter(|&v| v >= 1)
                .ok_or_else(|| {
                    media_err("revert_video requires a positive integer 'version'".into())
                })?;
            let scene_id = normalize_motion_scene_id(scene_raw);
            let attempt_id = payload
                .get("task_id")
                .and_then(Value::as_str)
                .and_then(safe_task_segment)
                .unwrap_or("revert");
            tofu_media_studio::motion::scene_revision::admit_scene_revision(
                &workdir,
                owner,
                &scene_id,
                tofu_media_studio::motion::scene_revision::SceneChange::Restore(version),
            )
            .map_err(|e| media_err(e.to_string()))?;

            let ffmpeg = tofu_media_studio::motion::cinema::resolve_binary(
                None,
                "TOFU_FFMPEG_PATH",
                "ffmpeg",
            )
            .unwrap_or_else(|| PathBuf::from("ffmpeg"));
            let ffprobe = tofu_media_studio::motion::cinema::resolve_binary(
                None,
                "TOFU_FFPROBE_PATH",
                "ffprobe",
            )
            .unwrap_or_else(|| PathBuf::from("ffprobe"));
            let hyperframes = tofu_media_studio::motion::cinema::resolve_binary(
                None,
                "TOFU_HYPERFRAMES_PATH",
                "hyperframes",
            )
            .unwrap_or_else(|| PathBuf::from("hyperframes"));
            let map_motion_err = |e: std::io::Error| {
                if e.kind() == std::io::ErrorKind::Interrupted || cancel.is_cancelled() {
                    DomainCliError::Cancelled
                } else {
                    media_err(e.to_string())
                }
            };
            let mut run_cmd = |cmd: &mut Command| run_domain_command(cmd, cancel, deadline);
            let req = tofu_media_studio::motion::scene_revision::SceneRevisionRequest {
                workdir: &workdir,
                attempt_id,
                owner_user_id: owner,
                scene_id: &scene_id,
                change: tofu_media_studio::motion::scene_revision::SceneChange::Restore(version),
                hyperframes: &hyperframes,
                ffmpeg: &ffmpeg,
                ffprobe: &ffprobe,
                subtitle_font: "",
            };
            let revised = tofu_media_studio::motion::scene_revision::revise_scene(
                &req,
                &mut run_cmd,
                &mut |_| Err(std::io::Error::other("author unused for revert_video")),
                || cancel.is_cancelled(),
            )
            .map_err(map_motion_err)?;
            Ok(json!({
                "ok": revised.applied,
                "scene": scene_id,
                "restored_version": version,
                "path": revised.path.to_string_lossy(),
                "duration_s": revised.duration,
                "version": revised.version,
            }))
        }
        _ => tofu_media_studio::motion::cinema::dispatch_cinema_op(op, payload).map_err(media_err),
    }
}

fn report_slug(topic: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in topic.chars().take(64) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "research-report".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn write_file_atomic(target: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

fn dispatch_research(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    let res_err = |message: String| DomainCliError::Remote {
        error_type: "ResearchError".to_owned(),
        message,
    };
    match op {
        "research_run" | "research_plan" | "produce_report" => {
            // Support the deliverable schema `{topic, depth?, lang?, sources?, out_path?}` cleanly
            // while preserving `{protocol, runs, claims, history}` for research decision/manuscript audit!
            let has_protocol_audit = payload.get("protocol").is_some()
                || payload.get("runs").is_some()
                || payload.get("claims").is_some()
                || payload.get("history").is_some();
            if let Some(topic) = payload
                .get("topic")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !has_protocol_audit {
                    let depth = payload
                        .get("depth")
                        .and_then(Value::as_str)
                        .unwrap_or("standard");
                    if !matches!(depth, "brief" | "standard" | "deep") {
                        return Err(res_err(format!(
                            "produce_report depth must be brief, standard, or deep (got '{depth}')"
                        )));
                    }
                    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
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

                    let default_headings: Vec<&str> = match (depth, lang) {
                        ("brief", "zh") => vec!["执行摘要", "核心发现", "结论与建议"],
                        ("brief", _) => {
                            vec![
                                "Executive Summary",
                                "Key Findings",
                                "Conclusions & Next Steps",
                            ]
                        }
                        ("deep", "zh") => vec![
                            "执行摘要",
                            "研究背景与范围",
                            "方法与证据来源",
                            "核心发现与分析",
                            "对比评估",
                            "风险与局限性",
                            "实施路线与建议",
                            "参考来源",
                        ],
                        ("deep", _) => vec![
                            "Executive Summary",
                            "Background & Scope",
                            "Methodology & Evidence Base",
                            "Core Findings & Analysis",
                            "Comparative Assessment",
                            "Limitations & Risks",
                            "Recommendations & Roadmap",
                            "References",
                        ],
                        (_, "zh") => {
                            vec![
                                "执行摘要",
                                "背景与问题定义",
                                "关键发现",
                                "局限与风险",
                                "结论与参考",
                            ]
                        }
                        _ => vec![
                            "Executive Summary",
                            "Context & Problem Framing",
                            "Key Findings & Analysis",
                            "Risks & Limitations",
                            "Conclusions & References",
                        ],
                    };

                    let custom_sections = payload.get("sections").and_then(Value::as_array);
                    let mut section_titles: Vec<String> = Vec::new();
                    let mut markdown = format!("# {topic}\n\n");
                    markdown.push_str(&format!(
                        "- **Depth**: `{depth}`\n- **Language**: `{lang}`\n- **Contract**: `{}`\n- **Grounded Sources**: {}\n\n",
                        tofu_research::research::program::PROGRAM_CONTRACT_VERSION,
                        sources.len()
                    ));

                    if let Some(custom) = custom_sections.filter(|a| !a.is_empty()) {
                        for (idx, sec) in custom.iter().enumerate() {
                            let heading = sec
                                .get("title")
                                .or_else(|| sec.get("heading"))
                                .and_then(Value::as_str)
                                .unwrap_or("Section");
                            let body = sec
                                .get("body")
                                .or_else(|| sec.get("content"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            section_titles.push(heading.to_owned());
                            markdown.push_str(&format!("## {}. {heading}\n\n", idx + 1));
                            if !body.trim().is_empty() {
                                markdown.push_str(body.trim());
                                markdown.push_str("\n\n");
                            }
                        }
                    } else {
                        for (idx, heading) in default_headings.iter().enumerate() {
                            section_titles.push((*heading).to_owned());
                            markdown.push_str(&format!("## {}. {heading}\n\n", idx + 1));
                            let blueprint =
                                tofu_research::research::writing_craft::section_writing_blueprint(
                                    match idx {
                                        0 => "abstract",
                                        1 => "introduction",
                                        2 => "method",
                                        3 => "experiments",
                                        _ => "conclusion",
                                    },
                                    "report",
                                );
                            if idx == default_headings.len() - 1 && !sources.is_empty() {
                                for (s_idx, src) in sources.iter().enumerate() {
                                    markdown.push_str(&format!("- [S{}] {src}\n", s_idx + 1));
                                }
                                markdown.push('\n');
                            } else {
                                markdown.push_str(&format!(
                                    "Structured synthesis for **{topic}** ({heading}).\n\n"
                                ));
                                if !blueprint.trim().is_empty() {
                                    let first_line = blueprint.lines().next().unwrap_or("").trim();
                                    if !first_line.is_empty() {
                                        markdown.push_str(&format!("> {first_line}\n\n"));
                                    }
                                }
                            }
                        }
                    }

                    if !sources.is_empty() && custom_sections.is_some() {
                        markdown.push_str("## References\n\n");
                        for (s_idx, src) in sources.iter().enumerate() {
                            markdown.push_str(&format!("- [S{}] {src}\n", s_idx + 1));
                        }
                        markdown.push('\n');
                    }

                    let unsourced =
                        tofu_research::research::document::unsourced_numbers(&markdown, &sources);
                    let word_count = markdown.split_whitespace().count();
                    let char_count = markdown.chars().count();
                    let sha256 = hex::encode(Sha256::digest(markdown.as_bytes()));

                    let written_path: Option<String> = if let Some(out_raw) = payload
                        .get("out_path")
                        .or_else(|| payload.get("output_path"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let target =
                            if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
                                resolve_confined_path(Path::new(ws), out_raw).map_err(res_err)?
                            } else {
                                PathBuf::from(out_raw)
                            };
                        write_file_atomic(&target, markdown.as_bytes()).map_err(|e| {
                            res_err(format!("failed writing report {}: {e}", target.display()))
                        })?;
                        Some(target.to_string_lossy().into_owned())
                    } else if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
                        let rel = format!("reports/{}.md", report_slug(topic));
                        let target = resolve_confined_path(Path::new(ws), &rel).map_err(res_err)?;
                        write_file_atomic(&target, markdown.as_bytes()).map_err(|e| {
                            res_err(format!("failed writing report {}: {e}", target.display()))
                        })?;
                        Some(target.to_string_lossy().into_owned())
                    } else {
                        None
                    };

                    return Ok(json!({
                        "ok": true,
                        "mode": "report",
                        "contract_version": tofu_research::research::program::PROGRAM_CONTRACT_VERSION,
                        "topic": topic,
                        "depth": depth,
                        "lang": lang,
                        "out_path": written_path,
                        "sections": section_titles,
                        "section_count": section_titles.len(),
                        "word_count": word_count,
                        "char_count": char_count,
                        "source_count": sources.len(),
                        "sha256": sha256,
                        "unsourced_numbers": unsourced,
                    }));
                }
            }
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
                "mode": "research_audit",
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
    let workspace_str = payload
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let resolve_ws_path = |raw: &str| -> Result<PathBuf, DomainCliError> {
        if let Some(ws) = workspace_str {
            resolve_confined_path(Path::new(ws), raw).map_err(ks_err)
        } else {
            Ok(PathBuf::from(raw))
        }
    };
    match op {
        "skills_list" => {
            let explicit = payload
                .get("skills_dir")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut roots: Vec<PathBuf> = Vec::new();
            if let Some(raw) = explicit {
                roots.push(resolve_ws_path(raw)?);
            } else {
                roots.push(resolve_ws_path(".agents/skills")?);
                if workspace_str.is_some() {
                    roots.push(resolve_ws_path(".codex/skills")?);
                }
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
                roots.iter().map(|r| r.to_string_lossy().into_owned()).collect();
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
            let path = resolve_ws_path(path_str)?;
            let resolved = if path.is_dir() {
                path.join("SKILL.md")
            } else {
                path
            };
            let raw = std::fs::read_to_string(&resolved).map_err(|e| ks_err(e.to_string()))?;
            let (meta, body) = tofu_knowledge_studio::skills::parse_frontmatter(&raw);
            let hints = resolved
                .parent()
                .map(tofu_knowledge_studio::skills::installer::detect_install_hints)
                .unwrap_or_default();
            Ok(json!({
                "ok": true,
                "path": resolved.to_string_lossy(),
                "frontmatter": Value::Object(meta),
                "body": body,
                "install_hints": hints,
            }))
        }
        "skills_manage" => {
            let dest_raw = payload
                .get("dest_dir")
                .or_else(|| payload.get("target_dir"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if dest_raw.is_some() { "install" } else { "validate" });

            if matches!(action, "uninstall" | "remove") {
                let skill_id = payload
                    .get("skill_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ks_err("uninstall requires 'skill_id'".into()))?;
                if !is_valid_skill_id(skill_id) {
                    return Err(ks_err(format!("invalid skill_id {skill_id:?}")));
                }
                let skills_parent = if let Some(raw_dir) = payload
                    .get("skills_dir")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    resolve_ws_path(raw_dir)?
                } else if workspace_str.is_some() {
                    resolve_ws_path(".agents/skills")?
                } else {
                    return Err(ks_err(
                        "uninstall requires 'skills_dir' or an active workspace".into(),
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
                return Ok(json!({
                    "ok": true,
                    "action": "uninstall",
                    "id": skill_id,
                    "removed": true,
                }));
            }

            let raw_root = payload
                .get("skill_root")
                .or_else(|| payload.get("source"))
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ks_err("skill_root, source, or path is required".into()))?;
            let source_path = resolve_ws_path(raw_root)?;
            let max_bytes = tofu_knowledge_studio::skills::installer::max_bytes_from(payload);

            // Support .zip skill archives transparently by extracting into a temporary staging dir.
            let mut zip_staging_guard: Option<tempfile::TempDir> = None;
            let inspect_root = if source_path.is_file()
                && source_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
            {
                let staging = create_skill_zip_staging_dir().map_err(|e| {
                    ks_err(format!("failed to create skill zip staging directory: {e}"))
                })?;
                let ignored = std::collections::HashSet::new();
                tofu_knowledge_studio::skills::zip_safe::safe_extract_zip_file(
                    &source_path,
                    staging.path(),
                    None,
                    &ignored,
                    max_bytes,
                    "Skill package must be a valid zip archive",
                )
                .map_err(|e| ks_err(e.to_string()))?;
                let staging_path = staging.path().to_path_buf();
                zip_staging_guard = Some(staging);
                staging_path
            } else {
                source_path.clone()
            };

            let result = (|| -> Result<Value, DomainCliError> {
                let resolved_root =
                    tofu_knowledge_studio::skills::installer::find_skill_root(&inspect_root)
                        .map_err(|e| ks_err(e.to_string()))?
                        .ok_or_else(|| {
                            ks_err(format!(
                                "no valid SKILL.md found under {}",
                                source_path.display()
                            ))
                        })?;
                let skill_md = resolved_root.join("SKILL.md");
                let meta = tofu_knowledge_studio::skills::installer::validate_skill_md(&skill_md)
                    .map_err(|e| ks_err(e.to_string()))?;
                let seal = tofu_knowledge_studio::skills::installer::skill_package_seal(
                    &resolved_root,
                    true,
                    max_bytes,
                )
                .map_err(|e| ks_err(e.to_string()))?;
                let hints =
                    tofu_knowledge_studio::skills::installer::detect_install_hints(&resolved_root);

                let mut installed_path = Value::Null;
                let mut copied_files: Option<usize> = None;
                let mut installed_id: Option<String> = None;
                if action == "install" {
                    let dest = if let Some(dest_str) = dest_raw {
                        resolve_ws_path(dest_str)?
                    } else {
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
                            .ok_or_else(|| {
                                ks_err("skills_manage(action='install') requires 'dest_dir', 'target_dir', or 'skill_id'".into())
                            })?;
                        if !is_valid_skill_id(&inferred_id) {
                            return Err(ks_err(format!("invalid skill_id {inferred_id:?}")));
                        }
                        let skills_parent = if let Some(raw_dir) = payload
                            .get("skills_dir")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            resolve_ws_path(raw_dir)?
                        } else if workspace_str.is_some() {
                            resolve_ws_path(".agents/skills")?
                        } else {
                            return Err(ks_err(
                                "skills_manage(action='install') requires 'dest_dir', 'skills_dir', or an active workspace".into(),
                            ));
                        };
                        installed_id = Some(inferred_id.clone());
                        skills_parent.join(&inferred_id)
                    };
                    if dest.exists() {
                        return Err(ks_err(format!(
                            "destination {} already exists; refusing to overwrite",
                            dest.display()
                        )));
                    }
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| ks_err(e.to_string()))?;
                    }
                    let count = tofu_knowledge_studio::skills::installer::copy_validated_tree(
                        &resolved_root,
                        &dest,
                        true,
                        max_bytes,
                    )
                    .map_err(|e| ks_err(e.to_string()))?;
                    installed_path = json!(dest.to_string_lossy());
                    copied_files = Some(count);
                } else if !matches!(
                    action,
                    "validate" | "inspect" | "seal" | "hash" | "fingerprint" | "install_hints"
                ) {
                    return Err(ks_err(format!(
                        "unsupported skills_manage action '{action}'; expected validate, inspect, seal, hash, install, or uninstall"
                    )));
                }

                Ok(json!({
                    "ok": true,
                    "action": action,
                    "id": installed_id,
                    "skill_root": resolved_root.to_string_lossy(),
                    "meta": Value::Object(meta),
                    "content_sha256": seal["content_sha256"],
                    "file_count": seal["file_count"],
                    "total_bytes": seal["total_bytes"],
                    "files": seal["files"],
                    "install_hints": hints,
                    "installed_path": installed_path,
                    "copied_files": copied_files,
                }))
            })();

            drop(zip_staging_guard);
            result
        }
        "knowledge_upsert" => {
            let (raw_name, text, kind) = if let Some(path_str) = payload
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let p = if let Some(ws) = payload.get("workspace").and_then(Value::as_str) {
                    resolve_confined_path(Path::new(ws), path_str).map_err(ks_err)?
                } else {
                    PathBuf::from(path_str)
                };
                let bytes = std::fs::read(&p)
                    .map_err(|e| ks_err(format!("failed reading {}: {e}", p.display())))?;
                let fname = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("document.txt")
                    .to_owned();
                let detected = tofu_knowledge_studio::knowledge::ingest::op_detect_kind(&json!({
                    "filename": fname,
                    "content_type": payload.get("content_type").cloned().unwrap_or(Value::Null),
                }))
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "text".to_owned());
                let (decoded, _warnings) =
                    tofu_knowledge_studio::knowledge::ingest::decode_plaintext_bytes(
                        &bytes,
                        4 * 1024 * 1024,
                    );
                (
                    payload
                        .get("name")
                        .or_else(|| payload.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or(&fname)
                        .to_owned(),
                    decoded,
                    detected,
                )
            } else {
                let text = payload
                    .get("content")
                    .or_else(|| payload.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ks_err("knowledge_upsert requires non-empty 'content'/'text' or 'path'".into())
                    })?
                    .to_owned();
                let name = payload
                    .get("name")
                    .or_else(|| payload.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("note.md")
                    .to_owned();
                (name, text, "text".to_owned())
            };

            if text.trim().is_empty() {
                return Err(ks_err("knowledge_upsert decoded empty document text".into()));
            }
            let sanitized_name =
                tofu_knowledge_studio::knowledge::store_domain::op_sanitize_display_name(&json!({
                    "name": raw_name
                }))
                .ok()
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.get("name").and_then(Value::as_str).map(str::to_owned))
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(raw_name);
            let chunks = tofu_knowledge_studio::knowledge::chunking::chunk_document(&text);
            let tokens = tofu_knowledge_studio::knowledge::tokenize::op_search_tokens(&json!({
                "text": text
            }))
            .map_err(|e| ks_err(e.to_string()))?;
            let sha256 = hex::encode(Sha256::digest(text.as_bytes()));
            let doc_id = payload
                .get("document_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("kb_{}", &sha256[..16]));
            Ok(json!({
                "ok": true,
                "id": doc_id,
                "name": sanitized_name,
                "kind": kind,
                "sha256": sha256,
                "size_bytes": text.len(),
                "text_chars": text.chars().count(),
                "chunk_count": chunks.len(),
                "chunks": chunks,
                "tokens": tokens,
            }))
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
        "orchestration_plan" | "orchestration_run" => {
            let (prepared, verdict) =
                tofu_orchestration::validation::prepare_definition(defn, true);
            let valid = verdict
                .get("ok")
                .or_else(|| verdict.get("valid"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(valid_defn) = prepared.as_ref().filter(|_| valid) else {
                let errors = verdict.get("errors").cloned().unwrap_or_else(|| json!([]));
                return Err(DomainCliError::Remote {
                    error_type: "OrchestrationValidationError".to_owned(),
                    message: format!("orchestration definition is invalid: {errors}"),
                });
            };
            let plan = tofu_orchestration::graph::compile_plan(valid_defn);
            let layout = tofu_orchestration::graph::project_definition_layout(valid_defn);
            let initial_phase = tofu_orchestration::validation::initial_phase_for_flow(valid_defn);
            let first_role = tofu_orchestration::validation::first_executed_role(valid_defn);
            let chat_projection =
                tofu_orchestration::validation::chat_projection_for_flow(valid_defn);
            if op == "orchestration_run" {
                let run_id = payload
                    .get("run_id")
                    .or_else(|| payload.get("task_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("orch-run");
                let init_state = tofu_orchestration::runner_policy::adapter_init_state(
                    run_id,
                    false,
                    chat_projection,
                );
                return Ok(json!({
                    "ok": true,
                    "mode": "run_prepared",
                    "run_id": run_id,
                    "initial_phase": initial_phase,
                    "first_role": first_role,
                    "chat_projection": chat_projection,
                    "adapter_state": init_state,
                    "verdict": verdict,
                    "plan": plan,
                    "layout": layout,
                }));
            }
            Ok(json!({
                "ok": true,
                "mode": "plan",
                "initial_phase": initial_phase,
                "first_role": first_role,
                "chat_projection": chat_projection,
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

type SharedOpSlot = Arc<(Mutex<Option<Result<Value, DomainCliError>>>, Condvar)>;

struct PanicNotifyGuard {
    state: SharedOpSlot,
    armed: bool,
    label: String,
}

impl Drop for PanicNotifyGuard {
    fn drop(&mut self) {
        if self.armed {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(Err(DomainCliError::Remote {
                    error_type: "Panic".to_owned(),
                    message: format!("domain tool {} panicked during execution", self.label),
                }));
            }
            cv.notify_all();
        }
    }
}

/// Thread-safe in-process dispatcher for linked pure-Rust domain tools.
pub struct DomainCliPool {
    closed: AtomicBool,
    close_token: CancelToken,
}

impl DomainCliPool {
    /// Create a new in-process domain tool dispatcher.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            close_token: CancelToken::new(),
        })
    }

    /// Create a default in-process domain tool dispatcher.
    pub fn discover_default(_data_root: Option<&Path>) -> Arc<Self> {
        Self::new()
    }

    fn execute_bounded<F>(
        &self,
        domain: DomainKind,
        op: &str,
        timeout: Option<Duration>,
        cancel: &CancelToken,
        work: F,
    ) -> (Result<Value, DomainCliError>, bool)
    where
        F: FnOnce(CancelToken, Option<Instant>) -> Result<Value, DomainCliError> + Send + 'static,
    {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return (Err(DomainCliError::Cancelled), false);
        }
        let deadline = match timeout {
            Some(dur) if dur.is_zero() => return (Err(timeout_error(domain, op, dur)), false),
            Some(dur) => Some(Instant::now() + dur),
            None => None,
        };
        let label = format!("{}::{op}", domain.crate_name());
        let state: SharedOpSlot = Arc::new((Mutex::new(None), Condvar::new()));
        let op_cancel = CancelToken::new();

        // Register wakeup hooks before waiting so a concurrent cancel or pool close
        // cannot slip past the check before `cv.wait`.
        let wake_for_cancel = Arc::clone(&state);
        let op_cancel_for_cancel = op_cancel.clone();
        let _cancel_guard = cancel.on_cancel(move || {
            let (lock, cv) = &*wake_for_cancel;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_all();
            drop(_guard);
            op_cancel_for_cancel.cancel("cancelled");
        });
        let wake_for_close = Arc::clone(&state);
        let op_cancel_for_close = op_cancel.clone();
        let _close_guard = self.close_token.on_cancel(move || {
            let (lock, cv) = &*wake_for_close;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_all();
            drop(_guard);
            op_cancel_for_close.cancel("domain_cli_pool_closed");
        });

        let worker_state = Arc::clone(&state);
        let worker_cancel = op_cancel.clone();
        let worker_label = label.clone();
        let worker = thread::spawn(move || {
            let mut panic_guard = PanicNotifyGuard {
                state: Arc::clone(&worker_state),
                armed: true,
                label: worker_label,
            };
            let res = work(worker_cancel, deadline);
            let (lock, cv) = &*worker_state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(res);
            panic_guard.armed = false;
            cv.notify_all();
        });

        let reap_grace = Duration::from_millis(super::command::REAP_GRACE_MS);
        let (lock, cv) = &*state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let timed_out = loop {
            if guard.is_some() || cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
                break false;
            }
            match deadline {
                Some(at) => {
                    let remaining = at.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break true;
                    }
                    let (next, _) = cv
                        .wait_timeout(guard, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next;
                }
                None => {
                    guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        };
        if let Some(res) = guard.take() {
            drop(guard);
            let _ = worker.join();
            return (res, true);
        }
        drop(guard);
        let reason = if timed_out {
            "domain_cli_timeout"
        } else {
            "cancelled"
        };
        op_cancel.cancel(reason);
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, finished) =
            super::command_background::wait_slot_until(cv, guard, Instant::now() + reap_grace);
        let finished_res = guard.take();
        drop(guard);
        if finished {
            let _ = worker.join();
            if let Some(res) = finished_res {
                if timed_out && matches!(res, Err(DomainCliError::Cancelled)) {
                    return (
                        Err(timeout_error(domain, op, timeout.unwrap_or_default())),
                        true,
                    );
                }
                return (res, true);
            }
        } else {
            eprintln!(
                "tofu-core-rs domain_cli: detached non-cooperative {label} worker after {}ms ({reason})",
                reap_grace.as_millis()
            );
            drop(worker);
        }
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            (Err(DomainCliError::Cancelled), true)
        } else {
            (
                Err(timeout_error(domain, op, timeout.unwrap_or_default())),
                true,
            )
        }
    }

    fn call_inner(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        timeout: Option<Duration>,
        cancel: &CancelToken,
    ) -> (Result<Value, DomainCliError>, bool) {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return (Err(DomainCliError::Cancelled), false);
        }
        if let Some(dur) = timeout {
            if dur.is_zero() {
                return (Err(timeout_error(domain, op, dur)), false);
            }
        }
        if matches!(op, "version" | "ping") {
            return (dispatch_in_process(domain, op, payload, cancel, None), true);
        }
        let op_owned = op.to_owned();
        let payload_owned = payload.clone();
        self.execute_bounded(domain, op, timeout, cancel, move |op_cancel, deadline| {
            dispatch_in_process(domain, &op_owned, &payload_owned, &op_cancel, deadline)
        })
    }

    /// Invoke `op` with `payload` for `domain` directly in-process, honoring cancellation.
    pub fn call(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        self.call_inner(domain, op, payload, None, cancel).0
    }

    /// Invoke `op` directly in-process, honoring `timeout`, cancellation, and pool close.
    pub fn call_with_timeout(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        self.call_inner(domain, op, payload, Some(timeout), cancel)
            .0
    }

    /// Invoke a domain tool operation and format its output as a [`ToolRun`].
    pub fn run_tool(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        let (result, entered) = self.call_inner(domain, op, payload, None, cancel);
        match result {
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
            Err(DomainCliError::Cancelled) => ToolRun::Cancelled { entered },
            Err(err) => ToolRun::Finished {
                output: format!("Error invoking {}::{op}: {err}", domain.crate_name()),
                is_error: true,
            },
        }
    }

    /// Mark the dispatcher closed so subsequent and in-flight calls fail with [`DomainCliError::Cancelled`].
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.close_token.cancel("domain_cli_pool_closed");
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
        assert_eq!(report["mode"], "report");
        let report_path = Path::new(report["out_path"].as_str().unwrap());
        assert!(report_path.is_file(), "report must be written to disk");
        let written = std::fs::read_to_string(report_path).unwrap();
        assert!(written.contains("# TofuDB Storage Parity"));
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

    #[test]
    fn call_with_timeout_zero_rejects_with_timeout() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();
        let err = pool
            .call_with_timeout(
                DomainKind::Project,
                "ping",
                &json!({}),
                Duration::ZERO,
                &cancel,
            )
            .expect_err("zero timeout must fail");
        assert!(
            matches!(err, DomainCliError::Remote { ref error_type, .. } if error_type == "Timeout"),
            "expected Timeout error, got {err:?}"
        );
    }

    #[test]
    fn execute_bounded_honors_timeout_and_mid_call_cancel_and_close() {
        use std::sync::{Condvar, Mutex};

        let make_gate = || Arc::new((Mutex::new((false, false)), Condvar::new()));
        let release = |gate: &Arc<(Mutex<(bool, bool)>, Condvar)>| {
            let (lock, cv) = &**gate;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.1 = true;
            cv.notify_all();
        };
        let wait_entered = |gate: &Arc<(Mutex<(bool, bool)>, Condvar)>| {
            let (lock, cv) = &**gate;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !g.0 {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "worker never entered");
                g = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner()).0;
            }
        };

        // 1. Timeout returns promptly even when work is non-cooperative.
        let pool = DomainCliPool::new();
        let gate = make_gate();
        let gate_w = Arc::clone(&gate);
        let pool_w = Arc::clone(&pool);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let res = pool_w.execute_bounded(
                DomainKind::Project,
                "slow",
                Some(Duration::from_millis(30)),
                &CancelToken::new(),
                move |_, _| {
                    let (lock, cv) = &*gate_w;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.0 = true;
                    cv.notify_all();
                    while !g.1 {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(json!({"ok": true}))
                },
            );
            let _ = tx.send(res);
        });
        wait_entered(&gate);
        let res = rx.recv_timeout(Duration::from_millis(1000));
        release(&gate);
        let _ = t.join();
        let (outcome, entered) = res.expect("execute_bounded hung past timeout");
        assert!(entered);
        assert!(
            matches!(outcome, Err(DomainCliError::Remote { ref error_type, .. }) if error_type == "Timeout"),
            "expected Timeout, got {outcome:?}"
        );

        // 2. Mid-call cancel returns Cancelled promptly.
        let gate2 = make_gate();
        let gate2_w = Arc::clone(&gate2);
        let pool_w2 = Arc::clone(&pool);
        let cancel = CancelToken::new();
        let cancel_w = cancel.clone();
        let (tx2, rx2) = std::sync::mpsc::channel();
        let t2 = std::thread::spawn(move || {
            let res = pool_w2.execute_bounded(
                DomainKind::Project,
                "slow",
                None,
                &cancel_w,
                move |op_cancel, _| {
                    let (lock, cv) = &*gate2_w;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.0 = true;
                    cv.notify_all();
                    while !g.1 {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(json!({"cancelled_seen": op_cancel.is_cancelled()}))
                },
            );
            let _ = tx2.send(res);
        });
        wait_entered(&gate2);
        cancel.cancel("user_stop");
        let res2 = rx2.recv_timeout(Duration::from_millis(1000));
        release(&gate2);
        let _ = t2.join();
        let (outcome2, entered2) = res2.expect("execute_bounded hung past cancel");
        assert!(entered2);
        assert_eq!(outcome2, Err(DomainCliError::Cancelled));

        // 3. Pool close cancels in-flight call promptly.
        let gate3 = make_gate();
        let gate3_w = Arc::clone(&gate3);
        let pool_w3 = Arc::clone(&pool);
        let (tx3, rx3) = std::sync::mpsc::channel();
        let t3 = std::thread::spawn(move || {
            let res = pool_w3.execute_bounded(
                DomainKind::Project,
                "slow",
                None,
                &CancelToken::new(),
                move |_, _| {
                    let (lock, cv) = &*gate3_w;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.0 = true;
                    cv.notify_all();
                    while !g.1 {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(json!({"ok": true}))
                },
            );
            let _ = tx3.send(res);
        });
        wait_entered(&gate3);
        pool.close();
        let res3 = rx3.recv_timeout(Duration::from_millis(1000));
        release(&gate3);
        let _ = t3.join();
        let (outcome3, entered3) = res3.expect("execute_bounded hung past pool.close()");
        assert!(entered3);
        assert_eq!(outcome3, Err(DomainCliError::Cancelled));
    }

    #[test]
    fn execute_bounded_reports_worker_panic_without_hanging() {
        let pool = DomainCliPool::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let pool_w = Arc::clone(&pool);
        let t = thread::spawn(move || {
            let res = pool_w.execute_bounded(
                DomainKind::Project,
                "boom",
                None,
                &CancelToken::new(),
                |_, _| panic!("synthetic domain panic"),
            );
            let _ = tx.send(res);
        });
        let (outcome, entered) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("panic must wake execute_bounded");
        let _ = t.join();
        assert!(entered);
        assert!(
            matches!(outcome, Err(DomainCliError::Remote { ref error_type, .. }) if error_type == "Panic"),
            "expected Panic error, got {outcome:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_domain_command_cancels_and_times_out_promptly() {
        let cancel = CancelToken::new();
        let cancel_w = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || {
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("4");
            let _ = tx.send(run_domain_command(&mut cmd, &cancel_w, None));
        });
        thread::sleep(Duration::from_millis(25));
        cancel.cancel("user_stop");
        let res = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("run_domain_command hung past cancel");
        let _ = t.join();
        assert_eq!(
            res.expect_err("expected interrupted").kind(),
            std::io::ErrorKind::Interrupted
        );

        let mut slow = Command::new("/bin/sleep");
        slow.arg("4");
        let start = Instant::now();
        let err = run_domain_command(
            &mut slow,
            &CancelToken::new(),
            Some(Instant::now() + Duration::from_millis(40)),
        )
        .expect_err("expected timeout");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout wait stalled: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn skill_zip_staging_dir_is_unique_private_and_raii_cleaned() {
        let unrelated =
            std::env::temp_dir().join(format!("tofu-skill-zip-unrelated-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&unrelated);
        let dir_a = create_skill_zip_staging_dir().expect("create staging a");
        let dir_b = create_skill_zip_staging_dir().expect("create staging b");
        let path_a: PathBuf = AsRef::<Path>::as_ref(&dir_a).to_path_buf();
        let path_b: PathBuf = AsRef::<Path>::as_ref(&dir_b).to_path_buf();
        assert_ne!(path_a, path_b);
        assert!(unrelated.is_dir(), "unrelated pre-existing dir must remain");
        let _ = std::fs::remove_dir_all(&unrelated);
        assert!(path_a.is_dir(), "staging dir a must exist");
        assert!(path_b.is_dir(), "staging dir b must exist");
        let pid_tag = format!("tofu-skill-zip-{}-", std::process::id());
        let name_a = path_a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert!(
            !name_a.starts_with(&pid_tag),
            "name must not be pid-based: {name_a}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::symlink_metadata(&path_a).unwrap().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::symlink_metadata(&path_b).unwrap().mode() & 0o777,
                0o700
            );
        }
        drop(dir_a);
        drop(dir_b);
        assert!(!path_a.exists(), "staging dir a must be cleaned on drop");
        assert!(!path_b.exists(), "staging dir b must be cleaned on drop");
    }
}
