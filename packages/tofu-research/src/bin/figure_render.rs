//! `tofu-figure-render` CLI for the deterministic HTML/SVG -> PDF figure
//! workshop.
//!
//! Usage:
//!   tofu-figure-render --list-renderers
//!   tofu-figure-render --request request.json   # or JSON on stdin with `-`
//!
//! On success prints the `FigureRenderReceipt` JSON and exits 0; on failure
//! prints the structured `FigureRenderError` JSON and exits 1.

use std::io::Read;
use std::process::ExitCode;
use tofu_research::research::figure_render::{
    available_renderers, render_figure, FigureRenderRequest,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--list-renderers") {
        let svg: Vec<String> = available_renderers(false)
            .into_iter()
            .map(|(backend, path)| format!("{}:{}", backend.as_str(), path.display()))
            .collect();
        let html: Vec<String> = available_renderers(true)
            .into_iter()
            .map(|(backend, path)| format!("{}:{}", backend.as_str(), path.display()))
            .collect();
        println!(
            "{}",
            serde_json::json!({"svg": svg, "html": html, "html_supported": !html.is_empty()})
        );
        return ExitCode::SUCCESS;
    }
    let request_path = args
        .iter()
        .position(|arg| arg == "--request")
        .and_then(|idx| args.get(idx + 1))
        .cloned();
    let raw = match request_path.as_deref() {
        Some("-") | None => {
            let mut buf = String::new();
            if let Err(err) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!(
                    "{}",
                    serde_json::json!({"code": "io_error", "message": err.to_string()})
                );
                return ExitCode::from(1);
            }
            buf
        }
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                eprintln!(
                    "{}",
                    serde_json::json!({"code": "io_error", "message": format!("cannot read {path}: {err}")})
                );
                return ExitCode::from(1);
            }
        },
    };
    let request: FigureRenderRequest = match serde_json::from_str(&raw) {
        Ok(req) => req,
        Err(err) => {
            eprintln!(
                "{}",
                serde_json::json!({"code": "invalid_request", "message": format!("invalid request JSON: {err}")})
            );
            return ExitCode::from(1);
        }
    };
    match render_figure(&request) {
        Ok(receipt) => {
            println!("{}", receipt.to_json_string());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{}", err.to_json_string());
            ExitCode::from(1)
        }
    }
}
