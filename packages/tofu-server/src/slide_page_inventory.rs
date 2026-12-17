//! Read a selected page from the owned persisted v2 PPTD snapshot for the
//! editor inventory and HTML. Both use the media studio authoring model.

use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};
use tofu_media_studio::slides::{
    pptd::{page_element_inventory, safe_rel, DEFAULT_HEIGHT, DEFAULT_WIDTH},
    pptx_qa::MAX_XML_BYTES,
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
    let raw_deck = workdir.join("deck");
    if !fs::symlink_metadata(&raw_deck)?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let deck = raw_deck.canonicalize()?;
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
        let manifest_path = root.join("deck.pptd");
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
        let path = safe_rel_nofollow(&self.root, relative)?;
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
    let bytes = read_regular_nofollow_bounded(path, MAX_XML_BYTES)?;
    let value: Value = serde_yaml::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    if !value.is_object() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

/// Resolve `source` relative to `root` without allowing symlink traversal
/// inside `root` (including intermediate directories and the final component).
pub(crate) fn safe_rel_nofollow(root: &Path, source: &Value) -> io::Result<PathBuf> {
    let root_str = root.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let resolved =
        PathBuf::from(safe_rel(root_str, source).map_err(|_| io::ErrorKind::InvalidData)?);
    let rel_text = source
        .as_str()
        .map(|s| s.trim().replace('\\', "/"))
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut rel_parts = Vec::new();
    for component in Path::new(&rel_text).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if rel_parts.pop().is_none() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            Component::Normal(part) => rel_parts.push(part),
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
    }
    if rel_parts.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut expected = root
        .canonicalize()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    for part in rel_parts {
        expected.push(part);
    }
    if resolved != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(expected)
}

/// Open `path` without following a final symlink or blocking on FIFOs/devices,
/// confirm `fstat` reports a regular file, and read at most `limit` bytes.
///
/// Hosted here (unconditionally compiled in `lib.rs`) rather than
/// `slide_page_patch` (which is gated to `target_os = "linux"`).
pub(crate) fn read_regular_nofollow_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    let (file, meta) = {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::io::Errno;

        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| match err {
            Errno::LOOP => io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to follow symbolic link",
            ),
            Errno::ISDIR | Errno::NXIO => {
                io::Error::new(io::ErrorKind::InvalidData, "path must be a regular file")
            }
            other => io::Error::from(other),
        })?;
        let file = fs::File::from(fd);
        let meta = file.metadata()?;
        (file, meta)
    };
    #[cfg(not(target_os = "linux"))]
    let (file, meta) = {
        let link_meta = fs::symlink_metadata(path)?;
        if link_meta.file_type().is_symlink() || !link_meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path must be a regular file",
            ));
        }
        let file = fs::File::open(path)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (link_meta.dev(), link_meta.ino()) != (meta.dev(), meta.ino()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file changed while opening",
                ));
            }
        }
        (file, meta)
    };
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "path must be a regular file",
        ));
    }
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds byte limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds byte limit",
        ));
    }
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn read_regular_nofollow_bounded_rejects_symlink_non_regular_and_sparse_oversize() {
        let root = tempfile::tempdir().expect("tempdir");
        let regular = root.path().join("ok.txt");
        fs::write(&regular, b"abcd").expect("write");
        assert_eq!(
            read_regular_nofollow_bounded(&regular, 4).expect("exact limit"),
            b"abcd"
        );
        let err = read_regular_nofollow_bounded(&regular, 3).expect_err("limit + 1 rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("byte limit"));

        let link = root.path().join("link.txt");
        symlink(&regular, &link).expect("symlink");
        assert_eq!(
            read_regular_nofollow_bounded(&link, 16)
                .expect_err("symlink rejected")
                .kind(),
            io::ErrorKind::InvalidData
        );

        let dangling = root.path().join("dangling.txt");
        symlink(root.path().join("missing.txt"), &dangling).expect("dangling");
        assert_eq!(
            read_regular_nofollow_bounded(&dangling, 16)
                .expect_err("dangling rejected")
                .kind(),
            io::ErrorKind::InvalidData
        );

        assert_eq!(
            read_regular_nofollow_bounded(root.path(), 16)
                .expect_err("directory rejected")
                .kind(),
            io::ErrorKind::InvalidData
        );

        assert_eq!(
            read_regular_nofollow_bounded(Path::new("/dev/null"), 16)
                .expect_err("char device rejected")
                .kind(),
            io::ErrorKind::InvalidData
        );

        assert_eq!(
            read_regular_nofollow_bounded(&root.path().join("absent"), 16)
                .expect_err("missing preserved")
                .kind(),
            io::ErrorKind::NotFound
        );

        let sparse = root.path().join("sparse.bin");
        fs::File::create(&sparse)
            .expect("create sparse")
            .set_len(MAX_XML_BYTES + 1)
            .expect("set_len");
        let err =
            read_regular_nofollow_bounded(&sparse, MAX_XML_BYTES).expect_err("sparse rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("byte limit"));
    }

    #[test]
    fn slide_page_inventory_rejects_in_deck_symlinks_and_oversized_yaml() {
        let root = tempfile::tempdir().expect("tempdir");
        let deck = root.path().canonicalize().expect("canon").join("deck");
        fs::create_dir_all(deck.join("pages")).expect("mkdir");
        let real_manifest = deck.join("real.pptd");
        fs::write(
            &real_manifest,
            "version: v2\nsize: [920, 520]\npages:\n  - pages/01.page\n",
        )
        .expect("write real manifest");
        symlink(&real_manifest, deck.join("deck.pptd")).expect("symlink manifest");
        let err = DeckSnapshot::open(deck.clone())
            .err()
            .expect("symlinked deck.pptd refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        fs::remove_file(deck.join("deck.pptd")).expect("rm link");
        fs::copy(&real_manifest, deck.join("deck.pptd")).expect("copy manifest");
        let real_page = deck.join("pages/real.page");
        fs::write(&real_page, "elements: []\n").expect("write real page");
        symlink(&real_page, deck.join("pages/01.page")).expect("symlink page");
        let snapshot = DeckSnapshot::open(deck.clone()).expect("open valid manifest");
        let err = snapshot.page(1).expect_err("symlinked page refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let huge_yaml = deck.join("pages/huge.page");
        let file = fs::File::create(&huge_yaml).expect("create sparse");
        file.set_len(MAX_XML_BYTES + 1).expect("set_len");
        let err = yaml_mapping(&huge_yaml).expect_err("oversized yaml refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("byte limit"),
            "unexpected error: {err}"
        );
    }
}
