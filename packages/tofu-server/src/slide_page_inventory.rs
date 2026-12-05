//! Read a selected page from the owned persisted v2 PPTD snapshot for the
//! editor inventory and HTML. Both use the media studio authoring model.

use serde_json::{json, Value};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tofu_media_studio::slides::pptd::{
    page_element_inventory, safe_rel, DEFAULT_HEIGHT, DEFAULT_WIDTH,
};

pub(crate) fn read(workdir: PathBuf, page_number: u32) -> io::Result<Option<Value>> {
    let Some(page) = read_page(workdir, page_number)? else {
        return Ok(None);
    };
    let elements = page_element_inventory(&page.page).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(Some(json!({
        "width": page.size[0], "height": page.size[1], "elements": elements,
    })))
}

pub(crate) fn html(workdir: PathBuf, page_number: u32) -> io::Result<Option<String>> {
    let Some(mut page) = read_page(workdir, page_number)? else {
        return Ok(None);
    };
    let elements = tofu_media_studio::slides::components::expand_page_components(&page.page)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    page.page["elements"] = Value::Array(elements);
    let root = page.deck.to_str().ok_or(io::ErrorKind::InvalidData)?;
    inline_image_sources(&mut page.page, root);
    crate::presentation_preview::render_page(
        page.size[0],
        page.size[1],
        root,
        &page.theme,
        &page.page,
    )
    .map(Some)
}

struct SelectedPage {
    deck: PathBuf,
    size: [i64; 2],
    theme: Value,
    page: Value,
}

fn read_page(workdir: PathBuf, page_number: u32) -> io::Result<Option<SelectedPage>> {
    let jobs = workdir
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .canonicalize()?;
    let expected = jobs.join(workdir.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let workdir = workdir.canonicalize()?;
    if workdir != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let deck = workdir.join("deck").canonicalize()?;
    if !deck.starts_with(&workdir) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let manifest_path = deck.join("deck.pptd").canonicalize()?;
    if !manifest_path.starts_with(&deck) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut manifest = yaml_mapping(&manifest_path)?;
    if manifest["version"] != "v2" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let size = match &manifest["size"] {
        Value::Null => [DEFAULT_WIDTH, DEFAULT_HEIGHT],
        Value::Array(size) if size.len() == 2 => [dimension(&size[0])?, dimension(&size[1])?],
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    let pages = manifest["pages"]
        .as_array()
        .filter(|pages| !pages.is_empty())
        .ok_or(io::ErrorKind::InvalidData)?;
    let index = page_number
        .checked_sub(1)
        .ok_or(io::ErrorKind::InvalidInput)? as usize;
    let Some(relative) = pages.get(index) else {
        return Ok(None);
    };
    let page_path = safe_rel(deck.to_str().ok_or(io::ErrorKind::InvalidData)?, relative)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let page = yaml_mapping(Path::new(&page_path))?;
    if !page["elements"].is_null() && !page["elements"].is_array() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(SelectedPage {
        deck,
        size,
        theme: manifest["theme"].take(),
        page,
    }))
}

fn inline_image_sources(value: &mut Value, root: &str) {
    match value {
        Value::Array(items) => {
            for item in items {
                inline_image_sources(item, root);
            }
        }
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("image")
                || object.get("elementType").and_then(Value::as_str) == Some("image")
            {
                if let Some(source) = object
                    .get_mut("src")
                    .filter(|source| !is_embedded_image(source))
                {
                    *source = crate::presentation_preview::embedded_image(root, source)
                        .map(Value::String)
                        .unwrap_or(Value::Null);
                }
            }
            for child in object.values_mut() {
                inline_image_sources(child, root);
            }
        }
        _ => {}
    }
}

fn is_embedded_image(source: &Value) -> bool {
    let Some((media, data)) = source
        .as_str()
        .and_then(|source| source.split_once(";base64,"))
    else {
        return false;
    };
    media.strip_prefix("data:image/").is_some_and(|subtype| {
        !subtype.is_empty()
            && subtype.bytes().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, b'+' | b'-' | b'.')
            })
    }) && !data.is_empty()
        && data.bytes().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, b'+' | b'/' | b'=')
        })
}

fn dimension(value: &Value) -> io::Result<i64> {
    value
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value as i64)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn yaml_mapping(path: &Path) -> io::Result<Value> {
    if !path.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let value: Value =
        serde_yaml::from_slice(&fs::read(path)?).map_err(|_| io::ErrorKind::InvalidData)?;
    if !value.is_object() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}
