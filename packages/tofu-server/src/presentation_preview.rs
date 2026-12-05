//! Prepare one uploaded PPTX page for the isolated browser preview. Only
//! media extracted by the OOXML importer is available to the document.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{collections::HashMap, fs, io, path::Path};
use tofu_media_studio::slides::{import_pptx::import_pptx_preview, pptd, render_html};

pub(crate) fn page_html(bytes: &[u8], index: usize) -> io::Result<(String, u32, u32)> {
    let work = tempfile::tempdir()?;
    let input = work.path().join("source.pptx");
    let deck = work.path().join("deck");
    fs::write(&input, bytes)?;
    let deck_root = deck.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let mut report = import_pptx_preview(
        input.to_str().ok_or(io::ErrorKind::InvalidData)?,
        deck_root,
        index + 1,
    )
    .map_err(|_| io::ErrorKind::InvalidData)?;
    if report["pages"].as_array().map(Vec::len) != Some(1) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let size = &report["manifest"]["size"];
    let width = dimension(&size[0])?;
    let height = dimension(&size[1])?;
    let theme = report["theme"].take();
    let page = &mut report["pages"][0]["data"];
    if let Some(elements) = page["elements"].as_array_mut() {
        for element in elements {
            if element["elementType"] == "image" {
                let source = embedded_image(deck_root, &element["src"])?;
                element["src"] = Value::String(source);
            }
        }
    }
    let html = render_page(i64::from(width), i64::from(height), deck_root, &theme, page)?;
    Ok((html, width, height))
}

pub(crate) fn render_page(
    width: i64,
    height: i64,
    deck_root: &str,
    theme: &Value,
    page: &Value,
) -> io::Result<String> {
    let body_style = pptd::text_style(&json!({"style":"$body"}), theme);
    let chart_font = body_style
        .get("fontFamily")
        .and_then(|value| {
            value
                .as_str()
                .or_else(|| value["ea"].as_str())
                .or_else(|| value["latin"].as_str())
        })
        .unwrap_or("sans-serif");
    let rendered = render_html::render_page_html(
        width,
        height,
        deck_root,
        theme,
        page,
        &HashMap::new(),
        chart_font,
        "",
    );
    let html = rendered["html"]
        .as_str()
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(html.to_owned())
}

fn dimension(value: &Value) -> io::Result<u32> {
    value
        .as_u64()
        .and_then(|number| number.try_into().ok())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

pub(crate) fn embedded_image(deck_root: &str, source: &Value) -> io::Result<String> {
    let path = pptd::safe_rel(deck_root, source).map_err(|_| io::ErrorKind::InvalidData)?;
    if !Path::new(&path).is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let bytes = fs::read(&path)?;
    let mime = match Path::new(&path)
        .extension()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpeg" | "jpg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    };
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}
