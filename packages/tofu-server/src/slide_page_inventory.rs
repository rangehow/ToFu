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
    let Some(page) = read_page(workdir, page_number)? else {
        return Ok(None);
    };
    render_editor_html(
        &page.deck,
        page.size,
        &page.theme,
        rendered_page(&page.page)?,
    )
    .map(Some)
}

pub(crate) fn render_editor_html(
    deck: &Path,
    size: [i64; 2],
    theme: &Value,
    mut page: Value,
) -> io::Result<String> {
    let root = deck.to_str().ok_or(io::ErrorKind::InvalidData)?;
    inline_image_sources(&mut page, root);
    crate::presentation_preview::render_page(size[0], size[1], root, theme, &page)
}

pub(crate) fn rendered_page(page: &Value) -> io::Result<Value> {
    let elements = tofu_media_studio::slides::components::expand_page_components(page)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let mut page = page.clone();
    page["elements"] = Value::Array(elements);
    Ok(page)
}

struct SelectedPage {
    deck: PathBuf,
    size: [i64; 2],
    theme: Value,
    page: Value,
}

fn read_page(workdir: PathBuf, page_number: u32) -> io::Result<Option<SelectedPage>> {
    let deck = owned_deck(&workdir)?;
    let snapshot = DeckSnapshot::open(deck)?;
    let Some((_, page)) = snapshot.page(page_number)? else {
        return Ok(None);
    };
    Ok(Some(SelectedPage {
        deck: snapshot.root,
        size: snapshot.size,
        theme: snapshot.theme,
        page,
    }))
}

pub(crate) fn owned_deck(workdir: &Path) -> io::Result<PathBuf> {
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
    Ok(deck)
}

pub(crate) struct DeckSnapshot {
    pub root: PathBuf,
    pub size: [i64; 2],
    pub theme: Value,
    pages: Vec<Value>,
}

impl DeckSnapshot {
    pub(crate) fn open(root: PathBuf) -> io::Result<Self> {
        let manifest_path = root.join("deck.pptd").canonicalize()?;
        if !manifest_path.starts_with(&root) {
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
        let Value::Array(pages) = manifest["pages"].take() else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if pages.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            root,
            size,
            theme: manifest["theme"].take(),
            pages,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.pages.len()
    }

    pub(crate) fn page(&self, number: u32) -> io::Result<Option<(PathBuf, Value)>> {
        let index = number.checked_sub(1).ok_or(io::ErrorKind::InvalidInput)? as usize;
        let Some(relative) = self.pages.get(index) else {
            return Ok(None);
        };
        let root = self.root.to_str().ok_or(io::ErrorKind::InvalidData)?;
        let path = safe_rel(root, relative)
            .map(PathBuf::from)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let page = yaml_mapping(&path)?;
        if !page["elements"].is_null() && !page["elements"].is_array() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some((path, page)))
    }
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
