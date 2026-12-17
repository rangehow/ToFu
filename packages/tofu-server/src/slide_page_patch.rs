//! Serialize owner-authorized editor edits and atomically publish source,
//! preview and editable PPTX together at the existing deck path.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use fs2::FileExt;
#[cfg(target_os = "linux")]
use rustix::fs::{renameat_with, RenameFlags, CWD};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::{
    fs::{self, File, Permissions},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tofu_browser::pdf_print::{managed_chromium, pdf_print};
use tofu_front_host::routes::slides::{job_owner, PagePatch};
use tofu_media_studio::slides::{
    export_pptx::write_pptx_package,
    ooxml::{atomic_write_bytes, parse_zip_directory},
    patch::apply_ops,
    pptd::validate_deck,
    pptx_qa::{inspect_pptx_package, MAX_PACKAGE_BYTES},
};

use crate::motion_subtitles::SOURCE_BYTES;
use crate::slide_page_inventory::{
    owned_deck, read_regular_nofollow_bounded, render_editor_html, rendered_page, DeckSnapshot,
};

const MAX_DECK_VERSIONS: usize = 12;

pub(crate) fn apply(request: PagePatch) -> io::Result<Value> {
    let deck = owned_deck(&request.workdir).map_err(|_| io::ErrorKind::PermissionDenied)?;
    let workdir = deck.parent().ok_or(io::ErrorKind::InvalidData)?;
    if workdir != request.workdir.canonicalize()? || deck.file_name() != Some("deck".as_ref()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let lock = crate::instance_lock::open_lockfile_nofollow(&workdir.join(".deck-edit.lock"))?;
    FileExt::lock_exclusive(&lock)?;

    let job_path = workdir.join("job.json");
    let job_witness = owned_job(&job_path, request.owner_user_id)?;
    let live_deck = fs::symlink_metadata(&deck)?;
    if !live_deck.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }

    let transaction = create_transaction_dir(workdir)?;
    let staged = transaction.path().join("deck");
    clone_deck(&deck, &staged)?;
    let snapshot = DeckSnapshot::open(staged.clone())?;
    let Some((target, original)) = snapshot.page(request.page)? else {
        return Ok(rejected("page is outside the presentation", &Value::Null));
    };
    let root = path_text(&staged)?;
    let change = apply_ops(root, &original, &request.operations);
    if change["errors"]
        .as_array()
        .is_some_and(|errors| !errors.is_empty())
    {
        return Ok(json!({"ok":false,"errors":change["errors"],"changes":change["changes"]}));
    }

    let mut pages = Vec::with_capacity(snapshot.len());
    let mut sources = vec![staged.join("deck.pptd")];
    for number in 1..=snapshot.len() {
        let (path, page) = snapshot
            .page(number as u32)?
            .ok_or(io::ErrorKind::InvalidData)?;
        if sources.contains(&path) {
            return Ok(rejected(
                "presentation contains repeated page sources",
                &change["changes"],
            ));
        }
        let mut page = rendered_page(if path == target {
            &change["raw"]
        } else {
            &page
        })?;
        if page["background"].is_null() {
            page["background"] = json!({"type":"solid","color":"#FFFFFF"});
        }
        page["path"] = json!(path
            .strip_prefix(&staged)
            .map_err(|_| io::ErrorKind::InvalidData)?);
        pages.push(page);
        sources.push(path);
    }
    let mut payload = json!({
        "width":snapshot.size[0], "height":snapshot.size[1], "size":snapshot.size,
        "root":root, "theme":snapshot.theme, "pages":pages,
    });
    let findings = validate_deck(&payload);
    if !findings.is_empty() {
        let errors: Vec<_> = findings
            .iter()
            .take(8)
            .map(|finding| format!("validation: {finding}"))
            .collect();
        return Ok(json!({"ok":false,"errors":errors,"changes":change["changes"]}));
    }

    let Some(output) = editable_pptx(&staged)? else {
        return Ok(rejected(
            "this deck requires a different editable PPTX export",
            &change["changes"],
        ));
    };
    match read_regular_nofollow_bounded(&output, MAX_PACKAGE_BYTES) {
        Ok(source) => {
            let entries = parse_zip_directory(&source).map_err(|_| io::ErrorKind::InvalidData)?;
            if entries
                .iter()
                .any(|entry| entry.name.starts_with("ppt/fonts/"))
            {
                return Ok(rejected(
                    "this edit needs embedded font export",
                    &change["changes"],
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let Some(chromium) = managed_chromium(&request.project_root) else {
        return Ok(rejected(
            "the isolated slide preview renderer is unavailable",
            &change["changes"],
        ));
    };
    let html = render_editor_html(
        &staged,
        snapshot.size,
        &payload["theme"],
        payload["pages"][request.page as usize - 1].clone(),
    )?;
    let (capture, _cancel) = pdf_print();
    let width = u32::try_from(snapshot.size[0]).map_err(|_| io::ErrorKind::InvalidData)?;
    let height = u32::try_from(snapshot.size[1]).map_err(|_| io::ErrorKind::InvalidData)?;
    let Ok(image) = capture.capture_editor_slide(&chromium, html, width, height) else {
        return Ok(rejected(
            "slide preview could not be rendered",
            &change["changes"],
        ));
    };
    let preview = staged
        .join("preview/pages")
        .join(format!("{:02}.png", request.page));
    let png = STANDARD
        .decode(image.png_base64)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    write_synced(&preview, &png)?;

    let output_text = path_text(&output)?;
    let expected_pages = snapshot.len();
    let output_permissions = publication_permissions(&output)?;
    if write_pptx_package(&json!({"out_path":output_text,"deck":payload.take()})).is_err()
        || inspect_pptx_package(output_text, Some(expected_pages))["ok"] != true
    {
        return Ok(rejected("editable PPTX export failed", &change["changes"]));
    }
    snapshot_deck(&staged, &sources, request.page)?;
    let source = serde_yaml::to_string(&change["raw"]).map_err(io::Error::other)?;
    write_synced(&target, source.as_bytes())?;
    sync_directories(&staged)?;

    let current_deck = fs::symlink_metadata(&deck)?;
    #[cfg(unix)]
    let deck_changed =
        (current_deck.dev(), current_deck.ino()) != (live_deck.dev(), live_deck.ino());
    #[cfg(not(unix))]
    let deck_changed = current_deck.modified().ok() != live_deck.modified().ok();
    if owned_job(&job_path, request.owner_user_id)? != job_witness
        || !current_deck.is_dir()
        || deck_changed
    {
        return Ok(rejected(
            "slide deck changed while the edit was prepared",
            &change["changes"],
        ));
    }
    if let Some(perms) = output_permissions {
        fs::set_permissions(&output, perms)?;
    }
    File::open(&output)?.sync_all()?;
    #[cfg(target_os = "linux")]
    {
        renameat_with(CWD, &staged, CWD, &deck, RenameFlags::EXCHANGE)?;
        File::open(transaction.path())?.sync_all()?;
        File::open(workdir)?.sync_all()?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let backup = transaction.path().join("previous");
        fs::rename(&deck, &backup)?;
        if let Err(err) = fs::rename(&staged, &deck) {
            let _ = fs::rename(&backup, &deck);
            return Err(err);
        }
    }
    Ok(json!({"ok":true,"changes":change["changes"],"errors":[],"layout_checked":false}))
}

fn owned_job(path: &Path, owner_user_id: i64) -> io::Result<Vec<u8>> {
    let bytes = read_regular_nofollow_bounded(path, SOURCE_BYTES).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidData {
            io::Error::new(io::ErrorKind::PermissionDenied, error)
        } else {
            error
        }
    })?;
    let job: Value = serde_json::from_slice(&bytes)?;
    if job_owner(job.get("user_id")) != owner_user_id || job["state"] == "running" {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(bytes)
}

fn rejected(message: &str, changes: &Value) -> Value {
    json!({"ok":false,"errors":[message],"changes":changes.as_array().map(Vec::as_slice).unwrap_or(&[])})
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let permissions = publication_permissions(path)?;
    atomic_write_bytes(path, bytes).map_err(io::Error::other)?;
    if let Some(permissions) = permissions {
        fs::set_permissions(path, permissions)?;
    }
    File::open(path)?.sync_all()
}

fn publication_permissions(path: &Path) -> io::Result<Option<Permissions>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Some(metadata.permissions()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                Ok(Some(Permissions::from_mode(0o600)))
            }
            #[cfg(not(unix))]
            {
                Ok(None)
            }
        }
        Err(error) => Err(error),
    }
}

fn clone_deck(source: &Path, dest: &Path) -> io::Result<()> {
    let source_meta = fs::symlink_metadata(source)?;
    if !source_meta.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        let permissions = source_meta.permissions();
        fs::DirBuilder::new()
            .mode(permissions.mode() & 0o7777)
            .create(dest)?;
        fs::set_permissions(dest, permissions)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(dest)?;
    }
    for item in fs::read_dir(source)? {
        let item = item?;
        let path = dest.join(item.file_name());
        let kind = item.file_type()?;
        if kind.is_dir() {
            clone_deck(&item.path(), &path)?;
        } else if kind.is_file() {
            hard_link_regular(&item.path(), &path)?;
        } else {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

fn hard_link_regular(source: &Path, dest: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(source)?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        fs::hard_link(source, dest)?;
        verify_linked_regular(dest)
    }
    #[cfg(not(unix))]
    {
        if fs::hard_link(source, dest).is_ok() {
            return verify_linked_regular(dest);
        }
        let bytes = read_regular_nofollow_bounded(source, MAX_PACKAGE_BYTES)?;
        fs::write(dest, bytes)
    }
}

fn verify_linked_regular(dest: &Path) -> io::Result<()> {
    // POSIX `linkat` without `AT_SYMLINK_FOLLOW` can still hard-link a raced-in symlink;
    // verify the linked inode's immutable type and remove it immediately on mismatch.
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => {
            let _ = fs::remove_file(dest);
            Err(io::ErrorKind::InvalidData.into())
        }
        Err(error) => {
            let _ = fs::remove_file(dest);
            Err(error)
        }
    }
}

fn sync_directories(root: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        for item in fs::read_dir(root)? {
            let item = item?;
            if item.file_type()?.is_dir() {
                sync_directories(&item.path())?;
            }
        }
        File::open(root)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Ok(())
    }
}

fn editable_pptx(deck: &Path) -> io::Result<Option<PathBuf>> {
    let mut candidate = None;
    for item in fs::read_dir(deck)? {
        let item = item?;
        let path = item.path();
        if path.extension().is_some_and(|suffix| suffix == "pptx") {
            if candidate.is_some() || !item.file_type()?.is_file() {
                return Ok(None);
            }
            candidate = Some(path);
        }
    }
    Ok(Some(candidate.unwrap_or_else(|| deck.join("deck.pptx"))))
}

fn snapshot_deck(deck: &Path, sources: &[PathBuf], page: u32) -> io::Result<()> {
    let versions = deck.join(".versions");
    match fs::symlink_metadata(&versions) {
        Ok(meta) if !meta.is_dir() => return Err(io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let index = versions.join("versions.json");
    let mut entries: Vec<Value> = match read_regular_nofollow_bounded(&index, SOURCE_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let greatest = entries
        .iter()
        .filter_map(|entry| entry["version"].as_u64())
        .max()
        .unwrap_or(0);
    let version = greatest.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
    fs::create_dir_all(&versions)?;
    let snapshot = versions.join(version.to_string());
    fs::create_dir(&snapshot)?;
    let mut files = Vec::with_capacity(sources.len());
    for source in sources {
        let relative = source
            .strip_prefix(deck)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let copy = snapshot.join(relative);
        fs::create_dir_all(copy.parent().ok_or(io::ErrorKind::InvalidData)?)?;
        hard_link_regular(source, &copy)?;
        files.push(path_text(relative)?);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    entries.push(json!({
        "version":version,"op":"patch","summary":format!("editor page {page}"),
        "files":files,"ts":now.as_secs_f64(),
    }));
    let stale = entries.len().saturating_sub(MAX_DECK_VERSIONS);
    for entry in entries.drain(0..stale) {
        if let Some(version) = entry["version"].as_u64() {
            fs::remove_dir_all(versions.join(version.to_string()))?;
        }
    }
    write_synced(&index, &serde_json::to_vec(&entries)?)
}

fn create_transaction_dir(workdir: &Path) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(Permissions::from_mode(0o700));
    builder.tempdir_in(workdir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn build_valid_deck(root: &Path, owner_user_id: i64, state: &str) -> PathBuf {
        let workdir = root.join("jobs").join("deck-job");
        let deck = workdir.join("deck");
        fs::create_dir_all(deck.join("pages")).unwrap();
        fs::write(
            workdir.join("job.json"),
            json!({"user_id": owner_user_id, "state": state}).to_string(),
        )
        .unwrap();
        fs::write(
            deck.join("deck.pptd"),
            "version: v2\nsize: [920, 520]\npages:\n  - pages/01.page\n",
        )
        .unwrap();
        fs::write(
            deck.join("pages/01.page"),
            concat!(
                "elements:\n",
                "  - elementId: heading\n",
                "    elementType: text\n",
                "    bounds: [20, 30, 500, 80]\n",
                "    content:\n",
                "      text: \"<p>Quarterly report</p>\"\n",
                "      fontSize: 34\n",
                "      color: \"#314258\"\n",
            ),
        )
        .unwrap();
        workdir
    }

    fn patch_request(
        workdir: PathBuf,
        project_root: PathBuf,
        owner: i64,
        page: u32,
        ops: Value,
    ) -> PagePatch {
        PagePatch {
            workdir,
            project_root,
            owner_user_id: owner,
            page,
            operations: ops.as_array().cloned().unwrap_or_default(),
        }
    }

    fn minimal_zip_with_entry(entry_name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let name = entry_name.as_bytes();
        let crc = crc32_ieee(data);
        let len = data.len() as u32;
        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        let cd_offset = out.len() as u32;
        // Central directory header
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name);
        let cd_size = (out.len() as u32) - cd_offset;
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn apply_enforces_path_confinement_owner_isolation_and_running_job_guard() {
        let root = tempfile::tempdir().expect("tempdir");
        let isolated_project = root.path().join("no-browser");
        fs::create_dir_all(&isolated_project).unwrap();

        // Missing deck directory -> PermissionDenied.
        let empty_job = root.path().join("jobs/empty");
        fs::create_dir_all(&empty_job).unwrap();
        let err = apply(patch_request(
            empty_job,
            isolated_project.clone(),
            7,
            1,
            json!([]),
        ))
        .expect_err("missing deck refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Symlinked deck escaping workdir -> PermissionDenied.
        let outside = root.path().join("outside-deck");
        fs::create_dir_all(&outside).unwrap();
        let escaped_job = root.path().join("jobs/escaped");
        fs::create_dir_all(&escaped_job).unwrap();
        symlink(&outside, escaped_job.join("deck")).unwrap();
        let err = apply(patch_request(
            escaped_job,
            isolated_project.clone(),
            7,
            1,
            json!([]),
        ))
        .expect_err("symlinked deck escaping workdir refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Wrong owner -> PermissionDenied.
        let workdir = build_valid_deck(root.path(), 7, "succeeded");
        let err = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            8,
            1,
            json!([]),
        ))
        .expect_err("foreign owner refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Running job -> PermissionDenied.
        fs::write(
            workdir.join("job.json"),
            r#"{"user_id":7,"state":"running"}"#,
        )
        .unwrap();
        let err = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            1,
            json!([]),
        ))
        .expect_err("running job refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Symlinked job.json -> PermissionDenied.
        let real_job = root.path().join("real-job.json");
        fs::write(&real_job, r#"{"user_id":7,"state":"succeeded"}"#).unwrap();
        fs::remove_file(workdir.join("job.json")).unwrap();
        symlink(&real_job, workdir.join("job.json")).unwrap();
        let err = apply(patch_request(workdir, isolated_project, 7, 1, json!([])))
            .expect_err("symlinked job.json refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn apply_rejects_bad_pages_ops_repeated_sources_embedded_fonts_and_preserves_live_deck() {
        let root = tempfile::tempdir().expect("tempdir");
        let isolated_project = root.path().join("no-browser");
        fs::create_dir_all(&isolated_project).unwrap();
        let workdir = build_valid_deck(root.path(), 7, "succeeded");
        let live_page = workdir.join("deck/pages/01.page");
        let original_bytes = fs::read(&live_page).unwrap();

        // Page 0 -> InvalidInput.
        let err = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            0,
            json!([]),
        ))
        .expect_err("page 0 refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Page out of bounds -> ok: false without mutating deck.
        let res = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            9,
            json!([]),
        ))
        .expect("out of range returns typed rejection");
        assert_eq!(res["ok"], false);
        assert_eq!(res["errors"][0], "page is outside the presentation");

        // Invalid patch operation targeting unknown element -> ok: false.
        let res = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            1,
            json!([{"op": "set_text", "target": "no-such-element", "text": "x"}]),
        ))
        .expect("unknown target returns ok: false");
        assert_eq!(res["ok"], false);
        assert!(!res["errors"].as_array().unwrap().is_empty());

        // Repeated page sources in deck.pptd -> ok: false.
        fs::write(
            workdir.join("deck/deck.pptd"),
            "version: v2\nsize: [920, 520]\npages:\n  - pages/01.page\n  - pages/01.page\n",
        )
        .unwrap();
        let res = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            1,
            json!([{"op": "set_text", "target": "heading", "text": "Updated"}]),
        ))
        .expect("repeated sources rejected cleanly");
        assert_eq!(res["ok"], false);
        assert_eq!(
            res["errors"][0],
            "presentation contains repeated page sources"
        );
        fs::write(
            workdir.join("deck/deck.pptd"),
            "version: v2\nsize: [920, 520]\npages:\n  - pages/01.page\n",
        )
        .unwrap();

        // Embedded font inside existing deck.pptx -> ok: false.
        let font_pptx = minimal_zip_with_entry("ppt/fonts/custom.fntdata", b"font-bytes");
        fs::write(workdir.join("deck/deck.pptx"), font_pptx).unwrap();
        let res = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            1,
            json!([{"op": "set_text", "target": "heading", "text": "Updated"}]),
        ))
        .expect("embedded font pptx rejected cleanly");
        assert_eq!(res["ok"], false);
        assert_eq!(res["errors"][0], "this edit needs embedded font export");

        // Multiple .pptx files -> ok: false.
        fs::write(workdir.join("deck/extra.pptx"), b"extra").unwrap();
        let res = apply(patch_request(
            workdir.clone(),
            isolated_project.clone(),
            7,
            1,
            json!([{"op": "set_text", "target": "heading", "text": "Updated"}]),
        ))
        .expect("ambiguous pptx files rejected cleanly");
        assert_eq!(res["ok"], false);
        assert_eq!(
            res["errors"][0],
            "this deck requires a different editable PPTX export"
        );
        fs::remove_file(workdir.join("deck/extra.pptx")).unwrap();
        fs::remove_file(workdir.join("deck/deck.pptx")).unwrap();

        // Live deck bytes remain 100% untouched across every failed transaction!
        assert_eq!(fs::read(&live_page).unwrap(), original_bytes);
    }

    #[test]
    fn clone_deck_and_snapshot_deck_enforce_symlink_safety_and_version_pruning() {
        let root = tempfile::tempdir().expect("tempdir");
        let src = root.path().join("src-deck");
        fs::create_dir_all(src.join("pages")).unwrap();
        let manifest = src.join("deck.pptd");
        let page = src.join("pages/01.page");
        fs::write(&manifest, "version: v2\n").unwrap();
        fs::write(&page, "elements: []\n").unwrap();

        // clone_deck copies tree and hard-links regular files.
        let dst = root.path().join("cloned-deck");
        clone_deck(&src, &dst).expect("clone succeeds");
        assert_eq!(
            fs::read_to_string(dst.join("deck.pptd")).unwrap(),
            "version: v2\n"
        );
        assert_eq!(
            fs::read_to_string(dst.join("pages/01.page")).unwrap(),
            "elements: []\n"
        );
        assert_eq!(editable_pptx(&dst).unwrap(), Some(dst.join("deck.pptx")));
        sync_directories(&dst).expect("sync_directories succeeds");

        // Symlink inside source deck is rejected with InvalidData.
        symlink(&manifest, src.join("bad-link")).unwrap();
        let bad_dst = root.path().join("cloned-bad");
        let err = clone_deck(&src, &bad_dst).expect_err("symlink inside deck rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // snapshot_deck records versions and prunes oldest snapshots beyond MAX_DECK_VERSIONS (12).
        let sources = vec![dst.join("deck.pptd"), dst.join("pages/01.page")];
        for step in 1..=(MAX_DECK_VERSIONS + 2) {
            snapshot_deck(&dst, &sources, step as u32).expect("snapshot recorded");
        }
        let versions_dir = dst.join(".versions");
        let entries: Vec<Value> =
            serde_json::from_slice(&fs::read(versions_dir.join("versions.json")).unwrap()).unwrap();
        assert_eq!(entries.len(), MAX_DECK_VERSIONS);
        assert_eq!(entries.first().unwrap()["version"], 3);
        assert_eq!(
            entries.last().unwrap()["version"],
            (MAX_DECK_VERSIONS + 2) as u64
        );
        assert!(!versions_dir.join("1").exists());
        assert!(!versions_dir.join("2").exists());
        assert!(versions_dir.join("3/pages/01.page").is_file());
        assert!(versions_dir
            .join(format!("{}/deck.pptd", MAX_DECK_VERSIONS + 2))
            .is_file());
    }

    #[test]
    fn slide_page_patch_rejects_root_symlinks_and_oversized_reads() {
        use std::io::Write;

        let root = tempfile::tempdir().expect("tempdir");
        let real_dir = root.path().join("real-deck");
        fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("deck.pptd");
        fs::write(&real_file, "version: v2\n").unwrap();

        let dir_link = root.path().join("deck-link");
        symlink(&real_dir, &dir_link).unwrap();
        let err = clone_deck(&dir_link, &root.path().join("cloned-link"))
            .expect_err("symlinked clone_deck root refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let file_link = root.path().join("file-link");
        symlink(&real_file, &file_link).unwrap();
        let err = publication_permissions(&file_link)
            .expect_err("symlinked publication_permissions refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let linked_dest = root.path().join("linked-symlink");
        assert_eq!(
            hard_link_regular(&file_link, &linked_dest)
                .expect_err("hard_link_regular refuses symlink")
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(fs::symlink_metadata(&linked_dest).is_err());

        symlink(&real_file, &linked_dest).unwrap();
        assert_eq!(
            verify_linked_regular(&linked_dest)
                .expect_err("verify_linked_regular removes raced symlink")
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(fs::symlink_metadata(&linked_dest).is_err());

        let versions_dir = real_dir.join(".versions");
        fs::create_dir_all(&versions_dir).unwrap();
        let outside_index = root.path().join("versions-target.json");
        fs::write(&outside_index, "[]").unwrap();
        symlink(&outside_index, versions_dir.join("versions.json")).unwrap();
        let err = snapshot_deck(&real_dir, std::slice::from_ref(&real_file), 1)
            .expect_err("symlinked versions.json refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let huge_job = root.path().join("huge-job.json");
        let mut job_file = File::create(&huge_job).unwrap();
        let prefix = br#"{"user_id":7,"state":"succeeded"}"#;
        job_file.write_all(prefix).unwrap();
        job_file
            .write_all(&vec![b' '; (SOURCE_BYTES as usize) + 1 - prefix.len()])
            .unwrap();
        let err = owned_job(&huge_job, 7).expect_err("oversized job.json refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let isolated_project = root.path().join("no-browser");
        fs::create_dir_all(&isolated_project).unwrap();
        let workdir = build_valid_deck(root.path(), 7, "succeeded");
        let huge_pptx = workdir.join("deck/deck.pptx");
        File::create(&huge_pptx)
            .unwrap()
            .set_len(MAX_PACKAGE_BYTES + 1)
            .unwrap();
        let err = apply(patch_request(
            workdir,
            isolated_project,
            7,
            1,
            json!([{"op": "set_text", "target": "heading", "text": "Updated"}]),
        ))
        .expect_err("oversized deck.pptx refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("byte limit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn transaction_dir_is_private_0700() {
        let root = tempfile::tempdir().expect("tempdir");
        let transaction = create_transaction_dir(root.path()).expect("transaction dir");
        let mode = fs::symlink_metadata(transaction.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "transaction dir must be 0o700");
    }

    #[test]
    fn apply_rejects_symlink_and_fifo_deck_edit_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        for existing in [true, false] {
            let root = tempfile::tempdir().expect("tempdir");
            let isolated_project = root.path().join("no-browser");
            fs::create_dir_all(&isolated_project).unwrap();
            let workdir = build_valid_deck(root.path(), 7, "succeeded");
            let victim = root.path().join("victim");
            if existing {
                fs::write(&victim, b"keep").unwrap();
            }
            symlink(&victim, workdir.join(".deck-edit.lock")).unwrap();
            let err = apply(patch_request(workdir, isolated_project, 7, 9, json!([])))
                .expect_err("symlink deck edit lock must be rejected");
            assert_ne!(err.kind(), io::ErrorKind::NotFound);
            if existing {
                assert_eq!(fs::read(&victim).unwrap(), b"keep");
            } else {
                assert!(
                    !victim.exists(),
                    "dangling symlink target must not be created"
                );
            }
        }

        let root = tempfile::tempdir().expect("tempdir");
        let isolated_project = root.path().join("no-browser");
        fs::create_dir_all(&isolated_project).unwrap();
        let workdir = build_valid_deck(root.path(), 7, "succeeded");
        let fifo = workdir.join(".deck-edit.lock");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let workdir_thread = workdir.clone();
        let project_thread = isolated_project.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let res = apply(patch_request(
                workdir_thread,
                project_thread,
                7,
                9,
                json!([]),
            ))
            .map(|_| ());
            let _ = tx.send(res);
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => {
                #[cfg(target_os = "linux")]
                let _unblock = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                panic!("slide_page_patch::apply blocked on FIFO lock");
            }
        };
        assert_eq!(
            res.expect_err("FIFO deck edit lock must be rejected")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
