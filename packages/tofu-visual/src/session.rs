//! High-level single-pass Chromium CDP visual render + audit + scene extraction
//! session shared by `tofu-research` (paper figures) and `tofu-media-studio` (slides).
//!
//! Uses `tofu_browser::pdf_print::managed_chromium` as the single Chromium discovery
//! authority and `tofu_browser::visual_session::execute_visual_batch` so a single
//! isolated browser launch performs DOM QA, custom slide layout measurement,
//! `VisualScene` extraction, vector PDF printing, and PNG preview capture together.

#![forbid(unsafe_code)]

use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};

pub use tofu_browser::pdf_print::managed_chromium;
pub use tofu_browser::visual_session::{PdfPageSpec, VisualPageRequest};

use crate::dom_qa::{build_dom_qa_js, evaluate_dom_qa, DomQaPolicy, UnifiedDomAudit};
use crate::scene::{build_scene_extract_js, PaletteTokens, VisualScene};

/// Discover Chromium through Tofu's single browser authority (`tofu-browser`).
pub fn discover_chromium(project_root: Option<&Path>) -> Option<PathBuf> {
    managed_chromium(project_root.unwrap_or_else(|| Path::new(".")))
}

/// One canvas render + audit request executed inside a single Chromium CDP session.
#[derive(Debug, Clone)]
pub struct VisualCanvasJob {
    pub html: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub capture_scale: f64,
    pub omit_background: bool,
    pub qa_policy: Option<DomQaPolicy>,
    pub extract_scene: bool,
    pub palette_tokens: Option<PaletteTokens>,
    pub extra_probes: Vec<(String, String)>,
    pub print_pdf: Option<PdfPageSpec>,
    pub capture_png: bool,
}

/// Complete output from one canvas inside a single-pass CDP batch.
#[derive(Debug, Clone)]
pub struct VisualCanvasOutcome {
    pub dom_audit: Option<UnifiedDomAudit>,
    pub scene: Option<VisualScene>,
    pub extra_probe_results: std::collections::BTreeMap<String, Value>,
    pub pdf_bytes: Option<Vec<u8>>,
    pub png_bytes: Option<Vec<u8>>,
    pub has_invalid_images: bool,
}

/// Execute a batch of visual canvas jobs (1 paper figure or N slide pages) inside
/// ONE network-isolated Chromium CDP session.
pub fn execute_canvas_batch(
    chromium_path: &Path,
    jobs: &[VisualCanvasJob],
) -> io::Result<Vec<VisualCanvasOutcome>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let requests: Vec<VisualPageRequest> = jobs
        .iter()
        .map(|job| {
            let mut eval_probes = Vec::new();
            if job.qa_policy.is_some() {
                eval_probes.push((
                    "__tofu_dom_qa".to_string(),
                    build_dom_qa_js(job.viewport_width, job.viewport_height),
                ));
            }
            if job.extract_scene {
                eval_probes.push((
                    "__tofu_visual_scene".to_string(),
                    build_scene_extract_js(job.width_pt, job.height_pt),
                ));
            }
            eval_probes.extend(job.extra_probes.iter().cloned());
            VisualPageRequest {
                html: job.html.clone(),
                viewport_width: job.viewport_width,
                viewport_height: job.viewport_height,
                capture_scale: job.capture_scale,
                omit_background: job.omit_background,
                eval_probes,
                print_pdf: job.print_pdf.clone(),
                capture_png: job.capture_png,
            }
        })
        .collect();

    let raw_outputs = tofu_browser::visual_session::execute_visual_batch(chromium_path, &requests)?;
    let mut outcomes = Vec::with_capacity(raw_outputs.len());
    for (job, mut raw) in jobs.iter().zip(raw_outputs) {
        let dom_audit = job.qa_policy.as_ref().map(|policy| {
            let probe = raw
                .probe_results
                .remove("__tofu_dom_qa")
                .unwrap_or(Value::Null);
            evaluate_dom_qa(&probe, policy)
        });
        let scene = if job.extract_scene {
            raw.probe_results
                .remove("__tofu_visual_scene")
                .and_then(|v| serde_json::from_value::<VisualScene>(v).ok())
                .map(|mut s| {
                    if let Some(tokens) = job.palette_tokens.clone() {
                        s.bind_palette_tokens(tokens);
                    }
                    s
                })
        } else {
            None
        };
        outcomes.push(VisualCanvasOutcome {
            dom_audit,
            scene,
            extra_probe_results: raw.probe_results,
            pdf_bytes: raw.pdf_bytes,
            png_bytes: raw.png_bytes,
            has_invalid_images: raw.has_invalid_images,
        });
    }
    Ok(outcomes)
}

/// Convenience helper for inspecting and/or rendering a single HTML canvas in one CDP pass.
pub fn execute_single_canvas(
    chromium_path: &Path,
    job: VisualCanvasJob,
) -> io::Result<VisualCanvasOutcome> {
    let mut out = execute_canvas_batch(chromium_path, &[job])?;
    out.pop()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty CDP batch output"))
}
