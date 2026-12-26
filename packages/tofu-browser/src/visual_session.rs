//! Single-pass network-isolated Chromium CDP visual inspection, vector scene
//! extraction, vector PDF printing, and PNG rasterization session.
//!
//! Eliminates repeated headless-Chromium cold starts across both paper-figure
//! rendering and slide-deck QA by loading each self-contained HTML canvas once
//! inside the same kernel-isolated (`unshare --net --pid`) DevTools pipe session
//! owned by [`crate::pdf_print`]. Document scripts remain disabled (`Emulation.
//! setScriptExecutionDisabled(true)`) and all external/file URLs remain blocked;
//! only caller-supplied read-only CDP `Runtime.evaluate` probes run after fonts
//! and embedded `data:` images finish decoding.

#![forbid(unsafe_code)]

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env, io,
    path::Path,
    time::{Duration, Instant},
};

use crate::pdf_print::{
    isolated_command, pdf_print, protocol_error, validate_viewport_bounds, PdfPrint, PRINT_TIMEOUT,
    SLIDE_MAX_PNG_BYTES,
};

/// Exact PDF print geometry passed to CDP `Page.printToPDF`.
#[derive(Debug, Clone)]
pub struct PdfPageSpec {
    pub paper_width_in: f64,
    pub paper_height_in: f64,
    pub margin_top_in: f64,
    pub margin_right_in: f64,
    pub margin_bottom_in: f64,
    pub margin_left_in: f64,
    pub prefer_css_page_size: bool,
    pub scale: f64,
}

impl PdfPageSpec {
    /// Construct a zero-margin PDF page specification from millimetres.
    pub fn from_mm(width_mm: f64, height_mm: f64, scale: f64) -> Self {
        const MM_PER_IN: f64 = 25.4;
        Self {
            paper_width_in: width_mm / MM_PER_IN,
            paper_height_in: height_mm / MM_PER_IN,
            margin_top_in: 0.0,
            margin_right_in: 0.0,
            margin_bottom_in: 0.0,
            margin_left_in: 0.0,
            prefer_css_page_size: true,
            scale: if scale.is_finite() && (0.1..=2.0).contains(&scale) {
                scale
            } else {
                1.0
            },
        }
    }
}

/// One self-contained HTML page to inspect and/or render inside a single CDP session.
#[derive(Debug, Clone)]
pub struct VisualPageRequest {
    pub html: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub capture_scale: f64,
    pub omit_background: bool,
    /// Ordered `(probe_name, js_expression)` pairs evaluated via CDP `Runtime.evaluate`
    /// with `returnByValue: true` after fonts and images settle.
    pub eval_probes: Vec<(String, String)>,
    pub print_pdf: Option<PdfPageSpec>,
    pub capture_png: bool,
}

/// Result collected from one HTML canvas inside a single-pass CDP visual session.
#[derive(Debug, Clone)]
pub struct VisualPageOutput {
    pub probe_results: BTreeMap<String, Value>,
    pub pdf_bytes: Option<Vec<u8>>,
    pub png_bytes: Option<Vec<u8>>,
    pub has_invalid_images: bool,
}

const SETTLE_EXPRESSION: &str = r#"(async () => {
  if (document.fonts && document.fonts.ready) {
    await document.fonts.ready;
  }
  const imgs = await Promise.allSettled(
    Array.from(document.images || [], img => img.decode ? img.decode() : Promise.resolve())
  );
  return { hasInvalidImages: imgs.some(r => r.status === 'rejected') };
})()"#;

fn validate_request(req: &VisualPageRequest) -> io::Result<f64> {
    let scale =
        validate_viewport_bounds(req.viewport_width, req.viewport_height, req.capture_scale)?;
    if let Some(pdf) = &req.print_pdf {
        if !pdf.paper_width_in.is_finite()
            || !pdf.paper_height_in.is_finite()
            || pdf.paper_width_in <= 0.1
            || pdf.paper_height_in <= 0.1
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid PDF paper dimensions",
            ));
        }
    }
    Ok(scale)
}

/// Execute one or more HTML visual inspection/render requests in ONE isolated
/// Chromium CDP process, returning outputs in matching order.
pub fn execute_visual_batch(
    executable: &Path,
    requests: &[VisualPageRequest],
) -> io::Result<Vec<VisualPageOutput>> {
    let (session, _cancel) = pdf_print();
    execute_visual_batch_with(session, executable, requests)
}

/// Cancelable variant of [`execute_visual_batch`] sharing [`PdfPrint`]'s cancellation token.
pub fn execute_visual_batch_with(
    session: PdfPrint,
    executable: &Path,
    requests: &[VisualPageRequest],
) -> io::Result<Vec<VisualPageOutput>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let mut scales = Vec::with_capacity(requests.len());
    for req in requests {
        scales.push(validate_request(req)?);
    }
    let budget = PRINT_TIMEOUT + Duration::from_secs(6 * requests.len() as u64);
    session.run(
        executable,
        Instant::now() + budget,
        &env::temp_dir(),
        isolated_command,
        |mut browser| {
            let page_session = browser.isolated_page()?;
            let mut outputs = Vec::with_capacity(requests.len());

            for (req, scale) in requests.iter().zip(scales) {
                browser.call(
                    Some(&page_session),
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": req.viewport_width,
                        "height": req.viewport_height,
                        "deviceScaleFactor": scale,
                        "mobile": false,
                    }),
                )?;
                if req.omit_background {
                    browser.call(
                        Some(&page_session),
                        "Emulation.setDefaultBackgroundColorOverride",
                        json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } }),
                    )?;
                } else {
                    browser.call(
                        Some(&page_session),
                        "Emulation.setDefaultBackgroundColorOverride",
                        json!({}),
                    )?;
                }

                browser.set_content(&page_session, req.html.clone())?;

                // Wait for embedded fonts and images to settle without arbitrary sleeps.
                let settle = browser.call(
                    Some(&page_session),
                    "Runtime.evaluate",
                    json!({
                        "expression": SETTLE_EXPRESSION,
                        "awaitPromise": true,
                        "returnByValue": true,
                    }),
                )?;
                let has_invalid_images = settle["result"]["value"]["hasInvalidImages"]
                    .as_bool()
                    .unwrap_or(false);

                // Run all requested read-only DOM measurement / scene extraction probes
                // against the exact settled layout in one browser pass.
                let mut probe_results = BTreeMap::new();
                for (name, expr) in &req.eval_probes {
                    let evaluated = browser.call(
                        Some(&page_session),
                        "Runtime.evaluate",
                        json!({
                            "expression": expr,
                            "awaitPromise": true,
                            "returnByValue": true,
                        }),
                    )?;
                    if evaluated.get("exceptionDetails").is_some() {
                        let desc = evaluated["exceptionDetails"]["exception"]["description"]
                            .as_str()
                            .or_else(|| evaluated["exceptionDetails"]["text"].as_str())
                            .unwrap_or("probe evaluation threw an exception");
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("visual probe '{name}' failed: {desc}"),
                        ));
                    }
                    let val = evaluated
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    probe_results.insert(name.clone(), val);
                }

                // Capture raster preview if requested.
                let png_bytes = if req.capture_png {
                    let capture = browser.call(
                        Some(&page_session),
                        "Page.captureScreenshot",
                        json!({
                            "format": "png",
                            "fromSurface": true,
                        }),
                    )?;
                    browser.check_location(Some(&page_session))?;
                    let data = capture["data"].as_str().ok_or_else(protocol_error)?;
                    if data.len() > SLIDE_MAX_PNG_BYTES.div_ceil(3) * 4
                        || !data.starts_with("iVBORw0KGgo")
                    {
                        return Err(protocol_error());
                    }
                    Some(STANDARD.decode(data).map_err(|_| protocol_error())?)
                } else {
                    None
                };

                // Print vector PDF if requested.
                let pdf_bytes = if let Some(pdf_spec) = &req.print_pdf {
                    let printed = browser.call(
                        Some(&page_session),
                        "Page.printToPDF",
                        json!({
                            "printBackground": true,
                            "preferCSSPageSize": pdf_spec.prefer_css_page_size,
                            "paperWidth": pdf_spec.paper_width_in,
                            "paperHeight": pdf_spec.paper_height_in,
                            "marginTop": pdf_spec.margin_top_in,
                            "marginBottom": pdf_spec.margin_bottom_in,
                            "marginLeft": pdf_spec.margin_left_in,
                            "marginRight": pdf_spec.margin_right_in,
                            "scale": pdf_spec.scale,
                        }),
                    )?;
                    browser.check_location(Some(&page_session))?;
                    let data = printed["data"].as_str().ok_or_else(protocol_error)?;
                    let bytes = STANDARD.decode(data).map_err(|_| protocol_error())?;
                    if !bytes.starts_with(b"%PDF-") {
                        return Err(protocol_error());
                    }
                    Some(bytes)
                } else {
                    None
                };

                outputs.push(VisualPageOutput {
                    probe_results,
                    pdf_bytes,
                    png_bytes,
                    has_invalid_images,
                });
            }

            Ok(outputs)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_print::managed_chromium;

    #[test]
    fn rejects_invalid_viewport_and_pdf_dimensions() {
        let bad_vp = VisualPageRequest {
            html: "<p>hi</p>".into(),
            viewport_width: 0,
            viewport_height: 100,
            capture_scale: 1.0,
            omit_background: false,
            eval_probes: Vec::new(),
            print_pdf: None,
            capture_png: false,
        };
        assert!(validate_request(&bad_vp).is_err());

        let bad_pdf = VisualPageRequest {
            html: "<p>hi</p>".into(),
            viewport_width: 200,
            viewport_height: 100,
            capture_scale: 1.0,
            omit_background: false,
            eval_probes: Vec::new(),
            print_pdf: Some(PdfPageSpec::from_mm(0.0, 50.0, 1.0)),
            capture_png: false,
        };
        assert!(validate_request(&bad_pdf).is_err());

        for bad_scale in [
            f64::MAX,
            1e30,
            1e15,
            3001.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            0.0,
            -1.0,
        ] {
            let huge = VisualPageRequest {
                html: "<p>hi</p>".into(),
                viewport_width: 200,
                viewport_height: 100,
                capture_scale: bad_scale,
                omit_background: false,
                eval_probes: Vec::new(),
                print_pdf: None,
                capture_png: false,
            };
            let err = validate_request(&huge).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "bad_scale={bad_scale:?}"
            );
        }
    }

    #[test]
    fn single_pass_cdp_runs_probes_png_and_vector_pdf_in_one_chromium_session() {
        let Some(chromium) = managed_chromium(Path::new(".")) else {
            return;
        };
        let html = r#"<!doctype html><html><head><meta charset="utf-8"><style>
          @page { size: 160mm 80mm; margin: 0; }
          html, body { margin: 0; padding: 0; width: 160mm; height: 80mm; background: #FFFFFF; }
          .card { box-sizing: border-box; position: absolute; left: 20px; top: 18px; width: 220px; height: 64px;
                  background: #F1F5F9; border: 1px solid #1D4E6E; color: #1E293B; font: 600 14px sans-serif; }
        </style></head><body><div class="card" data-region="panel_a">Unified CDP Session</div></body></html>"#;

        let req = VisualPageRequest {
            html: html.into(),
            viewport_width: 605,
            viewport_height: 302,
            capture_scale: 1.5,
            omit_background: false,
            eval_probes: vec![(
                "box_probe".into(),
                r#"(() => {
                  const el = document.querySelector('[data-region="panel_a"]');
                  const r = el.getBoundingClientRect();
                  return { region: el.dataset.region, w: Math.round(r.width), h: Math.round(r.height), text: el.textContent };
                })()"#
                    .into(),
            )],
            print_pdf: Some(PdfPageSpec::from_mm(160.0, 80.0, 1.0)),
            capture_png: true,
        };

        let outputs = execute_visual_batch(&chromium, &[req]).expect("single-pass CDP batch");
        assert_eq!(outputs.len(), 1);
        let out = &outputs[0];
        assert!(!out.has_invalid_images);
        assert_eq!(out.probe_results["box_probe"]["region"], "panel_a");
        assert_eq!(out.probe_results["box_probe"]["w"], 220);
        assert_eq!(out.probe_results["box_probe"]["h"], 64);
        assert_eq!(
            out.probe_results["box_probe"]["text"],
            "Unified CDP Session"
        );
        let png = out.png_bytes.as_ref().expect("png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let pdf = out.pdf_bytes.as_ref().expect("pdf");
        assert!(pdf.starts_with(b"%PDF-"));
    }
}
