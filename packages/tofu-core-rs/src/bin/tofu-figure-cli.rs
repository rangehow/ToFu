//! Direct CLI driver for ToFu's publication figure pipeline (ASSET paths relative to cwd):
//! - Expands `{{MATH:...}}` (Computer Modern LaTeX via pdflatex+dvisvgm) and `{{ICON:...}}`
//! - Renders vector and hybrid PDF via Headless Chromium with DOM overlap/aesthetic audit
//! - Extracts laid-out DOM/SVG geometry (`FigureVectorScene`) and exports a native
//!   editable OOXML `.pptx` + `.pptd.json` via `tofu-media-studio`

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::json;
use tofu_media_studio::slides::figure_pptx::export_figure_scene_to_pptx;
use tofu_research::research::figure_render::{
    extract_figure_vector_scene, render_figure, FigureInput, FigureRenderRequest,
};
use tofu_research::research::figure_studio::expand_all_figure_macros;

struct CliArgs {
    mode: String,
    input: PathBuf,
    out_pdf: Option<PathBuf>,
    out_pptx: Option<PathBuf>,
    width_mm: f64,
    height_mm: f64,
    scale: f64,
    title: Option<String>,
    palette: Option<String>,
    font_family: Option<String>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut it = std::env::args().skip(1);
    let mode = it.next().ok_or_else(|| {
        "usage: tofu-figure-cli <render|export-pptx> --input <file.html|file.svg> [--out-pdf <p>] [--out-pptx <p>] --width-mm <w> --height-mm <h> [--title <t>]".to_string()
    })?;
    if mode != "render" && mode != "export-pptx" {
        return Err(format!(
            "unknown subcommand `{mode}` (expected `render` or `export-pptx`)"
        ));
    }
    let mut input: Option<PathBuf> = None;
    let mut out_pdf: Option<PathBuf> = None;
    let mut out_pptx: Option<PathBuf> = None;
    let mut width_mm: f64 = 165.0;
    let mut height_mm: f64 = 72.0;
    let mut scale: f64 = 1.0;
    let mut title: Option<String> = None;
    let mut palette: Option<String> = None;
    let mut font_family: Option<String> = None;

    while let Some(flag) = it.next() {
        let next_val =
            |flag: &str, it: &mut dyn Iterator<Item = String>| -> Result<String, String> {
                it.next().ok_or_else(|| format!("missing value for {flag}"))
            };
        match flag.as_str() {
            "--input" => input = Some(PathBuf::from(next_val(&flag, &mut it)?)),
            "--out-pdf" => out_pdf = Some(PathBuf::from(next_val(&flag, &mut it)?)),
            "--out-pptx" => out_pptx = Some(PathBuf::from(next_val(&flag, &mut it)?)),
            "--width-mm" => {
                width_mm = next_val(&flag, &mut it)?
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --width-mm: {e}"))?;
            }
            "--height-mm" => {
                height_mm = next_val(&flag, &mut it)?
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --height-mm: {e}"))?;
            }
            "--scale" => {
                scale = next_val(&flag, &mut it)?
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --scale: {e}"))?;
            }
            "--title" => title = Some(next_val(&flag, &mut it)?),
            "--palette" => palette = Some(next_val(&flag, &mut it)?),
            "--font-family" => font_family = Some(next_val(&flag, &mut it)?),
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }
    let input = input.ok_or_else(|| "missing required `--input <file>`".to_string())?;
    Ok(CliArgs {
        mode,
        input,
        out_pdf,
        out_pptx,
        width_mm,
        height_mm,
        scale,
        title,
        palette,
        font_family,
    })
}

fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

fn run(args: CliArgs) -> Result<serde_json::Value, String> {
    let raw = fs::read_to_string(&args.input)
        .map_err(|e| format!("failed reading {}: {e}", args.input.display()))?;
    let workspace = std::env::current_dir().map_err(|e| e.to_string())?;
    let (source, _) =
        tofu_core_rs::engine::tools::paper_studio::expand_workspace_asset_placeholders(
            &workspace, &raw,
        )?;
    let expanded = expand_all_figure_macros(&source);
    let figure_input = if is_svg_path(&args.input) {
        FigureInput::Svg { content: expanded }
    } else {
        FigureInput::Html { content: expanded }
    };

    let pdf_target = args
        .out_pdf
        .clone()
        .or_else(|| args.out_pptx.as_ref().map(|p| p.with_extension("pdf")))
        .unwrap_or_else(|| args.input.with_extension("pdf"));

    let req = FigureRenderRequest {
        input: figure_input,
        output_path: pdf_target.to_string_lossy().into_owned(),
        width_mm: args.width_mm,
        height_mm: Some(args.height_mm),
        dpi: None,
        scale: None,
        margins_mm: None,
        palette: args.palette,
        font_family: args.font_family,
        base_font_size_pt: None,
        min_font_pt: None,
        renderer_path: None,
    };

    let mut pdf_receipt_json = serde_json::Value::Null;
    if args.mode == "render" {
        let receipt = render_figure(&req).map_err(|e| format!("render_figure failed: {e}"))?;
        pdf_receipt_json =
            serde_json::to_value(&receipt).map_err(|e| format!("receipt json error: {e}"))?;
    }

    let mut pptx_receipt_json = serde_json::Value::Null;
    if let Some(pptx_path) = args.out_pptx.as_deref() {
        let pptd_path = pptx_path.with_extension("pptd.json");
        let scene = extract_figure_vector_scene(&req)
            .map_err(|e| format!("extract_figure_vector_scene failed: {e}"))?;
        let scene_val =
            serde_json::to_value(&scene).map_err(|e| format!("scene json error: {e}"))?;
        pptx_receipt_json = export_figure_scene_to_pptx(
            &scene_val,
            pptx_path,
            Some(&pptd_path),
            args.scale,
            args.title.as_deref(),
        )
        .map_err(|e| format!("export_figure_scene_to_pptx failed: {e}"))?;
    } else if args.mode == "export-pptx" {
        return Err("`export-pptx` mode requires `--out-pptx <path.pptx>`".to_string());
    }

    Ok(json!({
        "ok": true,
        "mode": args.mode,
        "pdf": pdf_receipt_json,
        "pptx": pptx_receipt_json,
    }))
}

fn main() -> ExitCode {
    match parse_args().and_then(run) {
        Ok(val) => {
            println!("{val}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{{\"ok\":false,\"error\":{:?}}}", err);
            ExitCode::FAILURE
        }
    }
}
