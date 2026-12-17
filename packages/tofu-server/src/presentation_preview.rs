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
    let path = crate::slide_page_inventory::safe_rel_nofollow(Path::new(deck_root), source)?;
    let bytes = crate::slide_page_inventory::read_regular_nofollow_bounded(
        &path,
        tofu_media_studio::slides::pptx_qa::MAX_PART_BYTES,
    )?;
    let mime = match path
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tofu_media_studio::slides::pptx_qa::MAX_PART_BYTES;

    #[test]
    fn embedded_image_rejects_in_deck_symlink_directory_and_oversized_sparse_file() {
        let root = tempfile::tempdir().expect("tempdir");
        let deck = root.path().canonicalize().expect("canon").join("deck");
        fs::create_dir_all(deck.join("media/sub")).expect("mkdir");
        let deck_str = deck.to_str().expect("utf8");

        let real = deck.join("media/real.png");
        fs::write(&real, b"\x89PNG").expect("write png");
        let encoded = embedded_image(deck_str, &json!("media/real.png")).expect("regular image");
        assert!(encoded.starts_with("data:image/png;base64,"));

        let link = deck.join("media/link.png");
        symlink(&real, &link).expect("symlink");
        let err = embedded_image(deck_str, &json!("media/link.png"))
            .expect_err("in-deck symlink image refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let err =
            embedded_image(deck_str, &json!("media/sub")).expect_err("directory image refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let huge = deck.join("media/huge.png");
        let file = fs::File::create(&huge).expect("create sparse");
        file.set_len(MAX_PART_BYTES + 1).expect("set_len");
        let err = embedded_image(deck_str, &json!("media/huge.png"))
            .expect_err("oversized image refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("byte limit"),
            "unexpected error: {err}"
        );
    }
}
