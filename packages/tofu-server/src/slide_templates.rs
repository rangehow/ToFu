//! Import the design tokens of an owned PPTX upload. The original source and
//! its normalized theme become visible together in the slide template store.

use serde_json::{Map, Value};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tofu_core_utils::design_sys::fonts::{get_font, resolve_font};
use tofu_front_host::routes::slides::TemplateUpload;
use tofu_media_studio::slides::import_pptx::pptx_template_metadata;

pub(crate) fn import(data_dir: &Path, upload: TemplateUpload) -> io::Result<Value> {
    let root = data_dir.join("slides").join("templates");
    fs::create_dir_all(&root)?;
    let work = tempfile::tempdir_in(&root)?;
    let source = work.path().join("source.pptx");
    write_synced(&source, &upload.pptx)?;
    let mut template = pptx_template_metadata(source.to_str().ok_or(io::ErrorKind::InvalidInput)?)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let substitutions = normalize_fonts(&mut template["theme"]);
    let id = format!("tpl_{}", uuid::Uuid::new_v4().simple());
    template["template_id"] = Value::String(id.clone());
    template["title"] = Value::String(upload.title);
    template["font_substitutions"] = Value::Object(substitutions);

    let mut record = template.clone();
    record["owner_user_id"] = Value::from(upload.owner_user_id);
    if !upload.tenant_id.is_empty() {
        record["tenant_id"] = Value::String(upload.tenant_id);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    record["created_at"] = Value::from(now.as_secs_f64());
    write_synced(
        &work.path().join("template.json"),
        &serde_json::to_vec(&record)?,
    )?;
    fs::rename(work.path(), root.join(id))?;
    Ok(template)
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn normalize_fonts(theme: &mut Value) -> Map<String, Value> {
    let mut substitutions = Map::new();
    let Some(styles) = theme["textStyles"].as_object_mut() else {
        return substitutions;
    };
    for style in styles.values_mut() {
        let Some(original) = style["fontFamily"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let family = original.to_lowercase();
        let selected = resolve_font(original).or_else(|| {
            let serif = ["serif", "song", "宋", "ming", "明"]
                .iter()
                .any(|hint| family.contains(hint));
            get_font(if serif { "noto-serif-sc" } else { "misans" })
        });
        if let Some(face) = selected.filter(|face| face.family != original) {
            let replacement = Value::from(face.family);
            substitutions.insert(original.to_owned(), replacement.clone());
            style["fontFamily"] = replacement;
        }
    }
    substitutions
}
