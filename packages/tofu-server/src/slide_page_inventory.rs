//! Read a selected page from the owned persisted v2 PPTD snapshot. Expand
//! semantic components through the same media studio owner as slide authoring.

use serde_json::{json, Value};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tofu_media_studio::slides::pptd::{
    page_element_inventory, safe_rel, DEFAULT_HEIGHT, DEFAULT_WIDTH,
};

pub(crate) fn read(workdir: PathBuf, page_number: u32) -> io::Result<Option<Value>> {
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
    let manifest = yaml_mapping(&manifest_path)?;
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
    let elements = page_element_inventory(&page).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(Some(
        json!({"width": size[0], "height": size[1], "elements": elements}),
    ))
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
