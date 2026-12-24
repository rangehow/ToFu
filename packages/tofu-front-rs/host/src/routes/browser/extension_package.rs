//! Package the browser runtime and its caller-owned bridge credential.

use crate::auth::AuthContext;
use crate::routes::devices::mint_bridge_credential;
use crate::routes::non_v4::{build_stored_zip, plain_json_error, text_body_response};
use crate::routes::{query_param, require_owner_id, NativeRoutes};
use crate::BoxBody;
use http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, HOST, REFERER};
use http::{HeaderMap, Method, Response, StatusCode};
#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{open, openat, Dir, Mode, OFlags};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use url::Url;

const ARCHIVE_ROOT: &str = "tofu-browser-extension";
const RUNTIME_FILES: &[&str] = &[
    "manifest.json",
    "background.js",
    "origin_marker.js",
    "popup.html",
    "popup.js",
    "icon16.png",
    "icon48.png",
    "icon128.png",
];

fn package_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid browser extension package",
    )
}

#[cfg(unix)]
type DirHandle = OwnedFd;
#[cfg(not(unix))]
type DirHandle = PathBuf;

#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> io::Result<DirHandle> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    Ok(open(path, flags, Mode::empty())?)
}

#[cfg(not(unix))]
fn open_dir_nofollow(path: &Path) -> io::Result<DirHandle> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(package_error());
    }
    Ok(path.to_path_buf())
}

#[cfg(unix)]
fn open_subdir_nofollow(parent: &DirHandle, name: &str) -> io::Result<DirHandle> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    Ok(openat(parent, name, flags, Mode::empty())?)
}

#[cfg(not(unix))]
fn open_subdir_nofollow(parent: &DirHandle, name: &str) -> io::Result<DirHandle> {
    open_dir_nofollow(&parent.join(name))
}

#[cfg(unix)]
fn list_worker_scripts(worker: &DirHandle) -> io::Result<Vec<String>> {
    let mut workers = Vec::new();
    for entry in Dir::read_from(worker)? {
        let entry = entry?;
        let name = entry.file_name().to_str().map_err(|_| package_error())?;
        if name.ends_with(".js") && !name.starts_with('.') {
            if name.contains('\\') || name.chars().any(char::is_control) {
                return Err(package_error());
            }
            workers.push(name.to_owned());
        }
    }
    Ok(workers)
}

#[cfg(not(unix))]
fn list_worker_scripts(worker: &DirHandle) -> io::Result<Vec<String>> {
    let mut workers = Vec::new();
    for entry in std::fs::read_dir(worker)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_str().ok_or_else(package_error)?;
        if name.ends_with(".js") && !name.starts_with('.') {
            if name.contains('\\') || name.contains('/') || name.chars().any(char::is_control) {
                return Err(package_error());
            }
            workers.push(name.to_owned());
        }
    }
    Ok(workers)
}

#[cfg(unix)]
fn open_asset_file(parent: &DirHandle, name: &str) -> io::Result<File> {
    Ok(File::from(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?))
}

#[cfg(not(unix))]
fn open_asset_file(parent: &DirHandle, name: &str) -> io::Result<File> {
    let path = parent.join(name);
    let meta = std::fs::symlink_metadata(&path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(package_error());
    }
    File::open(&path)
}

fn read_asset(parent: &DirHandle, name: &str, remaining: &mut u64) -> io::Result<Vec<u8>> {
    let file = open_asset_file(parent, name)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() == 0 || info.len() > *remaining {
        return Err(package_error());
    }
    let mut bytes = Vec::new();
    file.take(*remaining + 1).read_to_end(&mut bytes)?;
    *remaining = remaining
        .checked_sub(bytes.len() as u64)
        .ok_or_else(package_error)?;
    if bytes.len() as u64 != info.len() {
        return Err(package_error());
    }
    Ok(bytes)
}

fn read_bundle(root: &Path, preseed_bytes: usize) -> io::Result<Vec<(String, Vec<u8>)>> {
    let root = open_dir_nofollow(root)?;
    let worker = open_subdir_nofollow(&root, "worker")?;
    let mut workers = list_worker_scripts(&worker)?;
    if workers.is_empty() || workers.len() + RUNTIME_FILES.len() + 1 > usize::from(u16::MAX) {
        return Err(package_error());
    }
    workers.sort_unstable();
    // Reserve the ZIP32 end record and the two headers for each file.
    let mut remaining = u64::from(u32::MAX) - 22;
    let overhead = |path: &str| 30 + 46 + 2 * path.len() as u64;
    let preseed = format!("{ARCHIVE_ROOT}/bridge_preseed.json");
    remaining = remaining
        .checked_sub(overhead(&preseed) + preseed_bytes as u64)
        .ok_or_else(package_error)?;
    let mut entries = Vec::new();
    let names = RUNTIME_FILES.iter().map(|name| (&root, *name, "")).chain(
        workers
            .iter()
            .map(|name| (&worker, name.as_str(), "worker/")),
    );
    for (directory, name, prefix) in names {
        let path = format!("{ARCHIVE_ROOT}/{prefix}{name}");
        remaining = remaining
            .checked_sub(overhead(&path))
            .ok_or_else(package_error)?;
        entries.push((path, read_asset(directory, name, &mut remaining)?));
    }
    let manifest: Value = serde_json::from_slice(&entries[0].1).map_err(|_| package_error())?;
    if manifest["manifest_version"] != 3
        || manifest["background"]["service_worker"] != "background.js"
    {
        return Err(package_error());
    }
    Ok(entries)
}

fn pairing_base(query: Option<&str>, headers: &HeaderMap) -> Option<String> {
    let host = headers.get(HOST)?.to_str().ok()?;
    let authority = host.parse::<http::uri::Authority>().ok()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .filter(|scheme| scheme.trim().eq_ignore_ascii_case("https"))
        .map_or("http", |_| "https");
    let requested = query_param(query, "base").unwrap_or_else(|| format!("{scheme}://{authority}"));
    let base = Url::parse(requested.trim()).ok()?;
    let expected = Url::parse(&format!("{}://{authority}", base.scheme())).ok()?;
    if !matches!(base.scheme(), "http" | "https")
        || base.origin() != expected.origin()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return None;
    }
    let prefix = base.path().trim_end_matches('/');
    let referer = headers
        .get(REFERER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Url::parse(value).ok());
    if referer.is_some_and(|url| {
        url.origin() != base.origin()
            || !url
                .path()
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
    }) {
        return None;
    }
    Some(format!("{}{prefix}", base.origin().ascii_serialization()))
}

pub(in crate::routes) async fn download_extension(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    query: Option<&str>,
    principal: Option<&AuthContext>,
) -> Response<BoxBody> {
    let Some((ctx, owner)) = principal.zip(require_owner_id(principal)) else {
        return plain_json_error(method, StatusCode::UNAUTHORIZED, "Authentication required");
    };
    let Some(server_url) = pairing_base(query, headers) else {
        return plain_json_error(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid browser pairing base",
        );
    };
    let root = routes.project_root().join("browser_extension");
    // The generated bridge key is an ASCII prefix and 16 random bytes in hex.
    let preseed_bytes = json!({
        "serverUrl":server_url, "bridgeSecret":format!("tofu_live_{}", "0".repeat(32)),
    })
    .to_string()
    .len();
    let mut entries = match crate::spawn_blocking(move || read_bundle(&root, preseed_bytes)).await {
        Ok(Ok(entries)) => entries,
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            return plain_json_error(
                method,
                StatusCode::NOT_FOUND,
                "Browser extension files were not found",
            );
        }
        _ => {
            return plain_json_error(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "browser_extension_package_unavailable",
            )
        }
    };
    let head = *method == Method::HEAD;
    let bytes = if head {
        Vec::new()
    } else {
        let Ok((_, token)) = mint_bridge_credential(routes, ctx, owner, "browser-extension").await
        else {
            return plain_json_error(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "browser_extension_credential_unavailable",
            );
        };
        let preseed = json!({"serverUrl":server_url,"bridgeSecret":token}).to_string();
        entries.push((
            format!("{ARCHIVE_ROOT}/bridge_preseed.json"),
            preseed.into_bytes(),
        ));
        build_stored_zip(&entries)
    };
    let mut response =
        text_body_response(method, StatusCode::OK, "application/zip", "no-store", bytes);
    response.headers_mut().insert(
        CONTENT_DISPOSITION,
        http::HeaderValue::from_static("attachment; filename=\"tofu-browser-extension.zip\""),
    );
    if head {
        response.headers_mut().remove(CONTENT_LENGTH);
    }
    response
}
