//! Safe, atomic official `cloudflared` binary installer through Tofu's shared
//! owner-bound `ResourceNetwork` (outbound proxy aware; zero shell scripts).
//!
//! Because `ResourceNetwork` uses `NetworkClient::exact` (which intentionally
//! disables automatic redirects so every cross-origin hop re-enters route
//! admission), this installer explicitly follows HTTP `301`/`302`/`303`/`307`/`308`
//! redirects across GitHub Releases (`github.com` -> `*.githubusercontent.com`)
//! while validating every redirect target and routing each hop through the
//! shared outbound network authority.

use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::io::Read;

#[cfg(unix)]
use flate2::read::GzDecoder;
use serde_json::{json, Value};
#[cfg(unix)]
use tar::Archive;
use tempfile::TempDir;
#[cfg(unix)]
use tofu_core_utils::self_update::archive::MAX_EXTRACTED_BYTES;
use tofu_front_host::routes::remote_access::{
    cloudflared_release_download, find_binary, frpc_release_asset_suffix, tailscale_static_arch,
    RemoteAccessBinary,
};
use tofu_mcp::network::NetworkError;

use crate::resource_network::ResourceNetwork;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_BINARY_BYTES: usize = 160 * 1024 * 1024;
const MIN_BINARY_BYTES: usize = 512 * 1024;
/// Standard HTTP client redirect loop guard (matches `reqwest::redirect::Policy::default`).
const MAX_REDIRECTS: usize = 10;
const TAILSCALE_STABLE_INDEX_URL: &str = "https://pkgs.tailscale.com/stable/?mode=json";
const FRP_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/fatedier/frp/releases/latest";

type FetchHopFuture = Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>>;

pub(crate) async fn install_binary(
    data_dir: PathBuf,
    network: Arc<ResourceNetwork>,
    binary: RemoteAccessBinary,
    owner: u64,
) -> Value {
    match binary {
        RemoteAccessBinary::Cloudflared => install(data_dir, network, owner).await,
        RemoteAccessBinary::Tailscale => install_tailscale(data_dir, network, owner).await,
        RemoteAccessBinary::Frpc => install_frpc(data_dir, network, owner).await,
    }
}

async fn install_tailscale(data_dir: PathBuf, network: Arc<ResourceNetwork>, owner: u64) -> Value {
    let Some(arch) = tailscale_static_arch(std::env::consts::OS, std::env::consts::ARCH) else {
        return json!({
            "binary": "tailscale",
            "status": "unsupported",
            "detail": format!(
                "Automatic static Tailscale installation is only supported on Linux (current: {}/{}).",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        });
    };

    match tokio::task::spawn_blocking({
        let data_dir = data_dir.clone();
        move || {
            (
                find_binary(&data_dir, "tailscale"),
                find_binary(&data_dir, "tailscaled"),
            )
        }
    })
    .await
    {
        Ok((Some(ts), Some(tsd))) => {
            return json!({
                "binary": "tailscale",
                "status": "already",
                "path": ts.to_string_lossy(),
                "daemon_path": tsd.to_string_lossy(),
            });
        }
        Ok(_) => {}
        Err(_) => {
            return json!({
                "binary": "tailscale",
                "status": "failed",
                "detail": "Install task failed.",
            });
        }
    }

    let Some(client) = network.client(owner) else {
        return json!({
            "binary": "tailscale",
            "status": "failed",
            "detail": "Outbound network client unavailable for this owner.",
        });
    };

    let fetch_meta = {
        let client = Arc::clone(&client);
        move |url: String, hop_timeout: Duration| -> FetchHopFuture {
            let client = Arc::clone(&client);
            Box::pin(async move {
                client
                    .send(&url, |http| {
                        http.get(&url)
                            .header("user-agent", "Tofu-RemoteAccess/1.0")
                            .header("accept", "application/json")
                            .timeout(hop_timeout)
                    })
                    .await
                    .map_err(describe_network_error)
            })
        }
    };

    let meta_bytes = match download_raw_bytes(
        TAILSCALE_STABLE_INDEX_URL,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        false,
        &fetch_meta,
    )
    .await
    {
        Ok(b) => b,
        Err(detail) => {
            return json!({
                "binary": "tailscale",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let (tarball_url, version) = match parse_tailscale_tarball_url(&meta_bytes, arch) {
        Ok(v) => v,
        Err(detail) => {
            return json!({
                "binary": "tailscale",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    install_tgz_binaries_from_url(
        data_dir,
        "tailscale",
        &["tailscale", "tailscaled"],
        &tarball_url,
        version,
        MIN_BINARY_BYTES,
        MAX_BINARY_BYTES,
        DOWNLOAD_TIMEOUT,
        false,
        move |url, hop_timeout| {
            let client = Arc::clone(&client);
            Box::pin(async move {
                client
                    .send(&url, |http| {
                        http.get(&url)
                            .header("user-agent", "Tofu-RemoteAccess/1.0")
                            .timeout(hop_timeout)
                    })
                    .await
                    .map_err(describe_network_error)
            })
        },
    )
    .await
}

async fn install_frpc(data_dir: PathBuf, network: Arc<ResourceNetwork>, owner: u64) -> Value {
    let Some(suffix) = frpc_release_asset_suffix(std::env::consts::OS, std::env::consts::ARCH)
    else {
        return json!({
            "binary": "frpc",
            "status": "unsupported",
            "detail": format!(
                "Automatic frpc installation is unsupported on {}/{}.",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        });
    };

    match tokio::task::spawn_blocking({
        let data_dir = data_dir.clone();
        move || find_binary(&data_dir, "frpc")
    })
    .await
    {
        Ok(Some(existing)) => {
            return json!({
                "binary": "frpc",
                "status": "already",
                "path": existing.to_string_lossy(),
            });
        }
        Ok(None) => {}
        Err(_) => {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": "Install task failed.",
            });
        }
    }

    let Some(client) = network.client(owner) else {
        return json!({
            "binary": "frpc",
            "status": "failed",
            "detail": "Outbound network client unavailable for this owner.",
        });
    };

    let fetch_meta = {
        let client = Arc::clone(&client);
        move |url: String, hop_timeout: Duration| -> FetchHopFuture {
            let client = Arc::clone(&client);
            Box::pin(async move {
                client
                    .send(&url, |http| {
                        http.get(&url)
                            .header("user-agent", "Tofu-RemoteAccess/1.0")
                            .header("accept", "application/vnd.github+json")
                            .timeout(hop_timeout)
                    })
                    .await
                    .map_err(describe_network_error)
            })
        }
    };

    let meta_bytes = match download_raw_bytes(
        FRP_LATEST_RELEASE_API_URL,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        false,
        &fetch_meta,
    )
    .await
    {
        Ok(b) => b,
        Err(detail) => {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let (tarball_url, version) = match parse_frp_release_url(&meta_bytes, suffix) {
        Ok(v) => v,
        Err(detail) => {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    install_tgz_binaries_from_url(
        data_dir,
        "frpc",
        &["frpc"],
        &tarball_url,
        version,
        MIN_BINARY_BYTES,
        MAX_BINARY_BYTES,
        DOWNLOAD_TIMEOUT,
        false,
        move |url, hop_timeout| {
            let client = Arc::clone(&client);
            Box::pin(async move {
                client
                    .send(&url, |http| {
                        http.get(&url)
                            .header("user-agent", "Tofu-RemoteAccess/1.0")
                            .timeout(hop_timeout)
                    })
                    .await
                    .map_err(describe_network_error)
            })
        },
    )
    .await
}

fn parse_tailscale_tarball_url(
    meta_bytes: &[u8],
    arch: &str,
) -> Result<(String, Option<String>), String> {
    let doc: Value = serde_json::from_slice(meta_bytes)
        .map_err(|_| "Tailscale release index returned malformed JSON.".to_owned())?;
    let version = doc
        .get("TarballsVersion")
        .or_else(|| doc.get("Version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let raw = doc
        .get("Tarballs")
        .and_then(|t| t.get(arch))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Tailscale release index missing tarball for arch '{arch}'."))?;
    let base = reqwest::Url::parse("https://pkgs.tailscale.com/stable/")
        .map_err(|_| "Invalid Tailscale release base URL.".to_owned())?;
    let resolved = base
        .join(raw)
        .map_err(|_| "Invalid Tailscale tarball URL.".to_owned())?;
    validate_redirect_url(&resolved, false)?;
    Ok((resolved.as_str().to_owned(), version))
}

fn parse_frp_release_url(
    meta_bytes: &[u8],
    suffix: &str,
) -> Result<(String, Option<String>), String> {
    let doc: Value = serde_json::from_slice(meta_bytes)
        .map_err(|_| "FRP GitHub release API returned malformed JSON.".to_owned())?;
    let version = doc
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let assets = doc
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "FRP release metadata missing assets list.".to_owned())?;
    let url = assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.starts_with("frp_") && n.ends_with(suffix))
        })
        .and_then(|a| a.get("browser_download_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("FRP release missing archive matching '{suffix}'."))?;
    let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid FRP asset URL.".to_owned())?;
    validate_redirect_url(&parsed, false)?;
    Ok((parsed.as_str().to_owned(), version))
}

async fn download_raw_bytes<F>(
    initial_url: &str,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_hop: &F,
) -> Result<Vec<u8>, String>
where
    F: Fn(String, Duration) -> FetchHopFuture,
{
    let deadline = Instant::now() + timeout;
    let mut current_url = initial_url.to_owned();
    let mut response = None;

    for hop in 0..=MAX_REDIRECTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timed out reaching release metadata endpoint.".to_owned());
        }
        let resp = fetch_hop(current_url.clone(), remaining).await?;
        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "Release metadata exceeded maximum redirect hops ({MAX_REDIRECTS})."
                ));
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!(
                        "Release metadata returned HTTP {} without Location header.",
                        status.as_u16()
                    )
                })?;
            let base = reqwest::Url::parse(&current_url)
                .map_err(|_| "Invalid metadata URL.".to_owned())?;
            let next_url = base
                .join(location)
                .map_err(|_| "Invalid redirect Location header.".to_owned())?;
            validate_redirect_url(&next_url, allow_insecure_loopback)?;
            current_url = next_url.as_str().to_owned();
            continue;
        }
        if !status.is_success() {
            return Err(format!(
                "Release metadata endpoint returned HTTP {}.",
                status.as_u16()
            ));
        }
        response = Some(resp);
        break;
    }

    let mut resp = response.ok_or_else(|| "Release metadata returned no response.".to_owned())?;
    let mut payload = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timed out reading release metadata.".to_owned());
        }
        match tokio::time::timeout(remaining, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if payload.len().saturating_add(chunk.len()) > max_bytes {
                    return Err("Release metadata exceeded size ceiling.".to_owned());
                }
                payload.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) => return Err("Connection interrupted reading release metadata.".to_owned()),
            Err(_) => return Err("Timed out reading release metadata.".to_owned()),
        }
    }
    Ok(payload)
}

#[allow(clippy::too_many_arguments)]
async fn install_tgz_binaries_from_url<F>(
    data_dir: PathBuf,
    label: &'static str,
    binary_names: &'static [&'static str],
    initial_url: &str,
    version: Option<String>,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_hop: F,
) -> Value
where
    F: Fn(String, Duration) -> FetchHopFuture,
{
    let bin_dir = data_dir.join("bin");
    let prepare_res = tokio::task::spawn_blocking({
        let bin_dir = bin_dir.clone();
        move || -> Result<Option<(File, TempDir)>, String> {
            fs::create_dir_all(&bin_dir)
                .map_err(|e| format!("Failed to create bin directory: {e}"))?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(bin_dir.join(format!(".{label}-install.lock")))
                .map_err(|e| format!("Failed to open install lock: {e}"))?;
            fs2::FileExt::lock_exclusive(&lock)
                .map_err(|e| format!("Another installation is in progress: {e}"))?;
            if binary_names.iter().all(|name| bin_dir.join(name).is_file()) {
                return Ok(None);
            }
            let scratch = tempfile::Builder::new()
                .prefix(&format!("{label}-"))
                .tempdir_in(&bin_dir)
                .map_err(|e| format!("Failed to create staging dir: {e}"))?;
            Ok(Some((lock, scratch)))
        }
    })
    .await;

    let (_lock, scratch) = match prepare_res {
        Ok(Ok(Some(parts))) => parts,
        Ok(Ok(None)) => {
            let primary = binary_names
                .first()
                .map(|n| bin_dir.join(n).to_string_lossy().into_owned());
            return json!({
                "binary": label,
                "status": "already",
                "path": primary,
                "version": version,
            });
        }
        Ok(Err(detail)) => return json!({ "binary": label, "status": "failed", "detail": detail }),
        Err(_) => {
            return json!({ "binary": label, "status": "failed", "detail": "Install task failed." })
        }
    };

    let payload = match download_release_bytes(
        initial_url,
        true,
        min_bytes,
        max_bytes,
        timeout,
        allow_insecure_loopback,
        &fetch_hop,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(detail) => {
            return json!({
                "binary": label,
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let publish_res = tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>, String> {
        let extracted = extract_named_binaries_from_tgz(&payload, scratch.path(), binary_names)?;
        let mut published = Vec::with_capacity(extracted.len());
        for (name, staged) in extracted {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("Failed to mark {name} executable: {e}"))?;
            }
            let target = bin_dir.join(name);
            fs::rename(&staged, &target)
                .map_err(|e| format!("Failed to publish {name} binary: {e}"))?;
            published.push(target);
        }
        Ok(published)
    })
    .await;

    match publish_res {
        Ok(Ok(paths)) => {
            let primary = paths.first().map(|p| p.to_string_lossy().into_owned());
            let daemon = paths.get(1).map(|p| p.to_string_lossy().into_owned());
            json!({
                "binary": label,
                "status": "installed",
                "path": primary,
                "daemon_path": daemon,
                "version": version,
            })
        }
        Ok(Err(detail)) => json!({
            "binary": label,
            "status": "failed",
            "detail": detail,
        }),
        Err(_) => json!({
            "binary": label,
            "status": "failed",
            "detail": "Binary publication task failed.",
        }),
    }
}

#[cfg(unix)]
fn extract_named_binaries_from_tgz(
    bytes: &[u8],
    staging_dir: &Path,
    binary_names: &[&'static str],
) -> Result<Vec<(&'static str, PathBuf)>, String> {
    extract_named_binaries_from_tgz_with_limits(
        bytes,
        staging_dir,
        binary_names,
        MAX_BINARY_BYTES as u64,
        MAX_EXTRACTED_BYTES,
    )
}

#[cfg(unix)]
fn extract_named_binaries_from_tgz_with_limits(
    bytes: &[u8],
    staging_dir: &Path,
    binary_names: &[&'static str],
    max_binary_bytes: u64,
    max_stream_bytes: u64,
) -> Result<Vec<(&'static str, PathBuf)>, String> {
    let stream_cap = max_stream_bytes.saturating_add(1);
    let binary_cap = max_binary_bytes.saturating_add(1);
    let gz = GzDecoder::new(bytes).take(stream_cap);
    let mut archive = Archive::new(gz);
    let mut found: Vec<(&'static str, PathBuf)> = Vec::new();
    let cleanup = |staged: &[(&'static str, PathBuf)]| {
        for (_, path) in staged {
            let _ = fs::remove_file(path);
        }
    };

    let scan_result: Result<(), String> = (|| {
        let entries = archive
            .entries()
            .map_err(|e| format!("Invalid tgz archive: {e}"))?;
        for entry in entries {
            let mut entry = entry.map_err(|e| format!("Archive entry error: {e}"))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry
                .path()
                .map_err(|e| format!("Archive path error: {e}"))?;
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(&matched) = binary_names.iter().find(|&&wanted| wanted == fname) else {
                continue;
            };
            if found.iter().any(|(n, _)| *n == matched) {
                return Err(format!(
                    "Duplicate executable '{matched}' found inside release archive."
                ));
            }
            if entry.size() > max_binary_bytes {
                return Err(format!(
                    "Extracted {matched} executable exceeds safety size ceiling."
                ));
            }
            let dest = staging_dir.join(format!("{matched}.staged"));
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .map_err(|e| format!("Failed to create extracted {matched}: {e}"))?;
            let copy_res = {
                let mut bounded_entry = (&mut entry).take(binary_cap);
                io::copy(&mut bounded_entry, &mut out)
            };
            let written = match copy_res {
                Ok(n) => n,
                Err(e) => {
                    drop(out);
                    let _ = fs::remove_file(&dest);
                    return Err(format!("Failed to extract {matched}: {e}"));
                }
            };
            if written == 0 {
                drop(out);
                let _ = fs::remove_file(&dest);
                return Err(format!("Extracted {matched} executable is empty."));
            }
            if written > max_binary_bytes {
                drop(out);
                let _ = fs::remove_file(&dest);
                return Err(format!(
                    "Extracted {matched} executable exceeds safety size ceiling."
                ));
            }
            out.sync_all().ok();
            found.push((matched, dest));
        }
        Ok(())
    })();

    let mut limited = archive.into_inner();
    if stream_cap.saturating_sub(limited.limit()) > max_stream_bytes {
        cleanup(&found);
        return Err("Decompressed release archive exceeds safety size ceiling.".to_owned());
    }
    if let Err(err) = scan_result {
        cleanup(&found);
        return Err(err);
    }

    // Drain to EOF within the same stream budget so `GzDecoder` verifies CRC32/ISIZE.
    let drain_res = io::copy(&mut limited, &mut io::sink());
    if stream_cap.saturating_sub(limited.limit()) > max_stream_bytes {
        cleanup(&found);
        return Err("Decompressed release archive exceeds safety size ceiling.".to_owned());
    }
    if let Err(e) = drain_res {
        cleanup(&found);
        return Err(format!("Invalid or corrupt gzip archive trailer: {e}"));
    }

    for &wanted in binary_names {
        if !found.iter().any(|(n, _)| *n == wanted) {
            cleanup(&found);
            return Err(format!(
                "Required executable '{wanted}' not found inside release archive."
            ));
        }
    }
    // Preserve deterministic order matching `binary_names`.
    found.sort_by_key(|(name, _)| {
        binary_names
            .iter()
            .position(|&w| w == *name)
            .unwrap_or(usize::MAX)
    });
    Ok(found)
}

#[cfg(not(unix))]
fn extract_named_binaries_from_tgz(
    _bytes: &[u8],
    _staging_dir: &Path,
    _binary_names: &[&'static str],
) -> Result<Vec<(&'static str, PathBuf)>, String> {
    Err("tgz binary extraction is not supported on this platform.".to_owned())
}

pub(crate) async fn install(data_dir: PathBuf, network: Arc<ResourceNetwork>, owner: u64) -> Value {
    let Some((download_url, is_tgz)) =
        cloudflared_release_download(std::env::consts::OS, std::env::consts::ARCH)
    else {
        return json!({
            "binary": "cloudflared",
            "status": "unsupported",
            "detail": format!("Unsupported host platform {}/{}", std::env::consts::OS, std::env::consts::ARCH),
        });
    };

    match tokio::task::spawn_blocking({
        let data_dir = data_dir.clone();
        move || find_binary(&data_dir, "cloudflared")
    })
    .await
    {
        Ok(Some(existing)) => {
            return json!({
                "binary": "cloudflared",
                "status": "already",
                "path": existing.to_string_lossy(),
            });
        }
        Ok(None) => {}
        Err(_) => {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": "Install task failed.",
            });
        }
    }

    let Some(client) = network.client(owner) else {
        return json!({
            "binary": "cloudflared",
            "status": "failed",
            "detail": "Outbound network client unavailable for this owner.",
        });
    };

    install_from_url(
        data_dir,
        download_url,
        is_tgz,
        MIN_BINARY_BYTES,
        MAX_BINARY_BYTES,
        DOWNLOAD_TIMEOUT,
        false,
        move |url, hop_timeout| {
            let client = Arc::clone(&client);
            Box::pin(async move {
                client
                    .send(&url, |http| {
                        http.get(&url)
                            .header("user-agent", "Tofu-RemoteAccess/1.0")
                            .timeout(hop_timeout)
                    })
                    .await
                    .map_err(describe_network_error)
            })
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_from_url<F>(
    data_dir: PathBuf,
    initial_url: &str,
    is_tgz: bool,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_hop: F,
) -> Value
where
    F: Fn(String, Duration) -> FetchHopFuture,
{
    let bin_dir = data_dir.join("bin");
    let target = bin_dir.join("cloudflared");
    let prepare_res = tokio::task::spawn_blocking({
        let bin_dir = bin_dir.clone();
        let target = target.clone();
        move || -> Result<Option<(File, TempDir)>, String> {
            fs::create_dir_all(&bin_dir)
                .map_err(|e| format!("Failed to create bin directory: {e}"))?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(bin_dir.join(".cloudflared-install.lock"))
                .map_err(|e| format!("Failed to open install lock: {e}"))?;
            fs2::FileExt::lock_exclusive(&lock)
                .map_err(|e| format!("Another installation is in progress: {e}"))?;
            // Re-check after acquiring exclusive lock in case a concurrent install just succeeded.
            if target.is_file() {
                return Ok(None);
            }
            let scratch = tempfile::Builder::new()
                .prefix("cloudflared-")
                .tempdir_in(&bin_dir)
                .map_err(|e| format!("Failed to create staging dir: {e}"))?;
            Ok(Some((lock, scratch)))
        }
    })
    .await;

    let (_lock, scratch) = match prepare_res {
        Ok(Ok(Some(parts))) => parts,
        Ok(Ok(None)) => {
            return json!({
                "binary": "cloudflared",
                "status": "already",
                "path": target.to_string_lossy(),
            });
        }
        Ok(Err(detail)) => {
            return json!({ "binary": "cloudflared", "status": "failed", "detail": detail })
        }
        Err(_) => {
            return json!({ "binary": "cloudflared", "status": "failed", "detail": "Install task failed." })
        }
    };

    let payload = match download_release_bytes(
        initial_url,
        is_tgz,
        min_bytes,
        max_bytes,
        timeout,
        allow_insecure_loopback,
        &fetch_hop,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(detail) => {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let publish_res = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        let staged = if is_tgz {
            let mut extracted =
                extract_named_binaries_from_tgz(&payload, scratch.path(), &["cloudflared"])?;
            extracted.pop().map(|(_, path)| path).ok_or_else(|| {
                "cloudflared executable not found inside release archive.".to_owned()
            })?
        } else {
            let staged = scratch.path().join("cloudflared.staged");
            let mut file =
                File::create(&staged).map_err(|e| format!("Failed to write staged binary: {e}"))?;
            file.write_all(&payload)
                .map_err(|e| format!("Failed to flush staged binary: {e}"))?;
            file.sync_all().ok();
            staged
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("Failed to mark cloudflared executable: {e}"))?;
        }
        fs::rename(&staged, &target)
            .map_err(|e| format!("Failed to publish cloudflared binary: {e}"))?;
        Ok(target)
    })
    .await;

    match publish_res {
        Ok(Ok(installed_path)) => json!({
            "binary": "cloudflared",
            "status": "installed",
            "path": installed_path.to_string_lossy(),
        }),
        Ok(Err(detail)) => json!({
            "binary": "cloudflared",
            "status": "failed",
            "detail": detail,
        }),
        Err(_) => json!({
            "binary": "cloudflared",
            "status": "failed",
            "detail": "Binary publication task failed.",
        }),
    }
}

async fn download_release_bytes<F>(
    initial_url: &str,
    is_tgz: bool,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_hop: &F,
) -> Result<Vec<u8>, String>
where
    F: Fn(String, Duration) -> FetchHopFuture,
{
    let deadline = Instant::now() + timeout;
    let mut current_url = initial_url.to_owned();
    let mut response = None;

    for hop in 0..=MAX_REDIRECTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(
                "Timed out reaching GitHub Releases to download cloudflared. Configure an outbound proxy in Settings -> Network, or install cloudflared manually."
                    .to_owned(),
            );
        }
        let resp = fetch_hop(current_url.clone(), remaining).await?;
        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "Cloudflare release download exceeded maximum redirect hops ({MAX_REDIRECTS})."
                ));
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!(
                        "Cloudflare release download returned HTTP {} without a Location redirect header.",
                        status.as_u16()
                    )
                })?;
            let base = reqwest::Url::parse(&current_url)
                .map_err(|_| "Invalid release download URL.".to_owned())?;
            let next_url = base.join(location).map_err(|_| {
                "Cloudflare release redirect Location header is invalid.".to_owned()
            })?;
            validate_redirect_url(&next_url, allow_insecure_loopback)?;
            current_url = next_url.as_str().to_owned();
            continue;
        }
        if !status.is_success() {
            return Err(format!(
                "Cloudflare release download returned HTTP {}. Configure an outbound proxy in Network Settings if GitHub is blocked.",
                status.as_u16()
            ));
        }
        response = Some(resp);
        break;
    }

    let mut resp = response.ok_or_else(|| {
        "Cloudflare release download did not receive a final response.".to_owned()
    })?;
    let mut payload = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(
                "Timed out while downloading cloudflared release binary. Check your outbound proxy in Settings -> Network."
                    .to_owned(),
            );
        }
        match tokio::time::timeout(remaining, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if payload.len().saturating_add(chunk.len()) > max_bytes {
                    return Err("Downloaded binary exceeded safety size ceiling.".to_owned());
                }
                payload.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) => {
                return Err(
                    "Connection interrupted while downloading cloudflared binary. Retry or check your outbound proxy in Settings -> Network."
                        .to_owned(),
                );
            }
            Err(_) => {
                return Err(
                    "Timed out while downloading cloudflared release binary. Check your outbound proxy in Settings -> Network."
                        .to_owned(),
                );
            }
        }
    }

    if payload.len() < min_bytes {
        return Err("Downloaded cloudflared artifact appears truncated.".to_owned());
    }
    validate_artifact_bytes(&payload, is_tgz)?;
    Ok(payload)
}

fn describe_network_error(err: NetworkError) -> String {
    match err {
        NetworkError::Authority(_) => {
            "Outbound network route policy refused the download request. Check Settings -> Network."
                .to_owned()
        }
        NetworkError::Http(e) if e.is_timeout() => {
            "Timed out reaching GitHub Releases to download cloudflared. Configure an outbound proxy in Settings -> Network, or install cloudflared manually."
                .to_owned()
        }
        NetworkError::RoutesExhausted | NetworkError::Http(_) => {
            "Could not reach GitHub Releases to download cloudflared. Configure an outbound proxy in Settings -> Network, or install cloudflared manually."
                .to_owned()
        }
    }
}

fn validate_redirect_url(url: &reqwest::Url, allow_insecure_loopback: bool) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Refused cloudflared redirect containing embedded credentials.".to_owned());
    }
    let Some(host_str) = url.host_str().filter(|s| !s.is_empty()) else {
        return Err("Refused cloudflared redirect without a hostname.".to_owned());
    };
    let bare_host = host_str.trim_matches(['[', ']']);
    let parsed_ip = bare_host.parse::<IpAddr>().ok();
    if allow_insecure_loopback {
        let is_loopback = parsed_ip.is_some_and(tofu_contracts::net::is_loopback_or_mapped)
            || bare_host.eq_ignore_ascii_case("localhost");
        if matches!(url.scheme(), "http" | "https") && is_loopback {
            return Ok(());
        }
    }
    if url.scheme() != "https" {
        return Err(format!(
            "Refused non-HTTPS redirect scheme '{}' while downloading cloudflared.",
            url.scheme()
        ));
    }
    match parsed_ip {
        Some(ip) => {
            if !tofu_contracts::net::ip_is_public(ip) {
                return Err("Refused cloudflared redirect to a non-public IP address.".to_owned());
            }
        }
        None => {
            let lower = bare_host.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
            {
                return Err("Refused cloudflared redirect to a local host.".to_owned());
            }
        }
    }
    Ok(())
}

fn validate_artifact_bytes(bytes: &[u8], is_tgz: bool) -> Result<(), String> {
    if is_tgz {
        if bytes.len() < 2 || bytes[0] != 0x1f || bytes[1] != 0x8b {
            return Err(
                "Downloaded cloudflared archive is not a valid gzip file. Check if a captive portal or proxy intercepted GitHub Releases."
                    .to_owned(),
            );
        }
        return Ok(());
    }
    #[cfg(windows)]
    if bytes.len() < 2 || &bytes[..2] != b"MZ" {
        return Err(
            "Downloaded cloudflared file is not a valid Windows executable. Check if a captive portal or proxy intercepted GitHub Releases."
                .to_owned(),
        );
    }
    #[cfg(not(windows))]
    if bytes.len() < 4 || &bytes[..4] != b"\x7fELF" {
        return Err(
            "Downloaded cloudflared file is not a valid ELF executable. Check if a captive portal or proxy intercepted GitHub Releases."
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn no_redirect_client() -> reqwest::Client {
        tofu_front_host::ensure_tls_crypto_provider();
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("test client")
    }

    fn spawn_http_script(
        responses: Vec<(&'static str, Vec<u8>)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let mut seen_paths = Vec::new();
            for (head, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("timeout");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut request_line = String::new();
                reader.read_line(&mut request_line).expect("request line");
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_owned();
                seen_paths.push(path);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let formatted_head = head.replace("{ADDR}", &addr.to_string());
                let header = format!(
                    "{formatted_head}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).expect("write head");
                stream.write_all(&body).expect("write body");
                stream.flush().expect("flush");
            }
            seen_paths
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn follows_github_style_multi_hop_302_redirects_and_installs_binary() {
        let mut fake_elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
        fake_elf.resize(4096, 0x90);
        let (base, server) = spawn_http_script(vec![
            (
                "HTTP/1.1 302 Found\r\nLocation: /releases/download/2026.12.0/cloudflared-linux-amd64\r\n",
                Vec::new(),
            ),
            (
                "HTTP/1.1 302 Found\r\nLocation: http://{ADDR}/cdn/cloudflared-asset?sig=ok\r\n",
                Vec::new(),
            ),
            ("HTTP/1.1 200 OK\r\n", fake_elf.clone()),
        ]);

        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let initial_url = format!("{base}/releases/latest/download/cloudflared-linux-amd64");
        let result = install_from_url(
            data_dir.path().to_path_buf(),
            &initial_url,
            false,
            1024,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            move |url, timeout| {
                let client = client.clone();
                Box::pin(async move {
                    client
                        .get(&url)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| format!("http error: {e}"))
                })
            },
        )
        .await;

        assert_eq!(result["status"], "installed", "unexpected result: {result}");
        let installed_path = data_dir.path().join("bin").join("cloudflared");
        assert_eq!(fs::read(&installed_path).expect("read binary"), fake_elf);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&installed_path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        let seen = server.join().expect("server thread");
        assert_eq!(
            seen,
            vec![
                "/releases/latest/download/cloudflared-linux-amd64",
                "/releases/download/2026.12.0/cloudflared-linux-amd64",
                "/cdn/cloudflared-asset?sig=ok",
            ]
        );
    }

    #[tokio::test]
    async fn fails_cleanly_when_redirect_loop_exceeds_max_hops() {
        let hops = Arc::new(AtomicUsize::new(0));
        let responses = (0..=MAX_REDIRECTS)
            .map(|_| ("HTTP/1.1 302 Found\r\nLocation: /loop\r\n", Vec::new()))
            .collect();
        let (base, server) = spawn_http_script(responses);
        let client = no_redirect_client();
        let hops_counter = Arc::clone(&hops);
        let err = download_release_bytes(
            &format!("{base}/loop"),
            false,
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &move |url, timeout| {
                let client = client.clone();
                let counter = Arc::clone(&hops_counter);
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::Relaxed);
                    client
                        .get(&url)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| format!("http error: {e}"))
                })
            },
        )
        .await
        .expect_err("loop must fail");

        assert!(
            err.contains("maximum redirect hops"),
            "unexpected error: {err}"
        );
        assert_eq!(hops.load(Ordering::Relaxed), MAX_REDIRECTS + 1);
        let _ = server.join().expect("server thread");
    }

    #[tokio::test]
    async fn rejects_html_captive_portal_payload_even_on_http_200() {
        let html = b"<html><body>Please sign in to campus Wi-Fi</body></html>".repeat(40);
        let (base, server) = spawn_http_script(vec![("HTTP/1.1 200 OK\r\n", html)]);
        let client = no_redirect_client();
        let err = download_release_bytes(
            &format!("{base}/cloudflared"),
            false,
            64,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &move |url, timeout| {
                let client = client.clone();
                Box::pin(async move {
                    client
                        .get(&url)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| format!("http error: {e}"))
                })
            },
        )
        .await
        .expect_err("HTML payload must fail");

        assert!(
            err.contains("not a valid ELF executable"),
            "unexpected error: {err}"
        );
        let _ = server.join().expect("server thread");
    }

    #[test]
    fn redirect_url_validator_allows_github_cdn_and_blocks_downgrade_or_private_hosts() {
        let ok_urls = [
            "https://github.com/cloudflare/cloudflared/releases/download/2026.12.0/cloudflared-linux-amd64",
            "https://release-assets.githubusercontent.com/github-production-release-asset/123?sig=abc",
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/456",
        ];
        for raw in ok_urls {
            let parsed = reqwest::Url::parse(raw).expect("parse");
            assert!(
                validate_redirect_url(&parsed, false).is_ok(),
                "expected allowed URL: {raw}"
            );
        }

        let blocked_urls = [
            "http://github.com/cloudflare/cloudflared",
            "https://user:pass@github.com/cloudflare/cloudflared",
            "https://127.0.0.1/secret",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/internal",
            "https://192.168.1.1/router",
            "https://localhost/internal",
            "https://[::1]/internal",
            "https://0.1.2.3/internal",
            "https://192.0.0.1/internal",
            "https://198.18.0.1/internal",
            "https://240.0.0.1/internal",
            "https://[2001:db8::1]/internal",
            "https://[2001::1]/internal",
            "https://[2001:10::1]/internal",
            "https://[2001:20::1]/internal",
            "https://[2002:7f00:0001::1]/internal",
            "https://[64:ff9b::127.0.0.1]/internal",
            "https://[::ffff:0:8.8.8.8]/internal",
            "https://[4000::1]/internal",
        ];
        for raw in blocked_urls {
            let parsed = reqwest::Url::parse(raw).expect("parse");
            assert!(
                validate_redirect_url(&parsed, false).is_err(),
                "expected blocked URL: {raw}"
            );
        }
    }

    #[test]
    fn redirect_url_validator_treats_ipv4_mapped_loopback_as_loopback() {
        for raw in [
            "http://[::ffff:127.0.0.1]/release",
            "https://[::ffff:127.0.0.1]:8443/release",
            "http://[::ffff:127.0.0.2]/release",
        ] {
            let parsed = reqwest::Url::parse(raw).expect("parse");
            assert!(
                validate_redirect_url(&parsed, true).is_ok(),
                "expected mapped loopback allowed when allow_insecure_loopback=true: {raw}"
            );
            assert!(
                validate_redirect_url(&parsed, false).is_err(),
                "expected mapped loopback blocked when allow_insecure_loopback=false: {raw}"
            );
        }

        let non_loopback_mapped =
            reqwest::Url::parse("http://[::ffff:10.0.0.1]/release").expect("parse");
        assert!(validate_redirect_url(&non_loopback_mapped, true).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn installs_tailscale_dual_binaries_and_frpc_from_tgz_archives() {
        use flate2::{write::GzEncoder, Compression};
        use tar::{Builder, Header};

        // Build a valid in-memory .tgz containing tailscale_1.80.0_amd64/{tailscale,tailscaled}.
        let mut tgz_buf = Vec::new();
        {
            let enc = GzEncoder::new(&mut tgz_buf, Compression::default());
            let mut tar = Builder::new(enc);
            for (rel, content) in [
                (
                    "tailscale_1.80.0_amd64/tailscale",
                    b"\x7fELF-ts-cli-bin".as_slice(),
                ),
                (
                    "tailscale_1.80.0_amd64/tailscaled",
                    b"\x7fELF-ts-daemon-bin".as_slice(),
                ),
            ] {
                let mut hdr = Header::new_gnu();
                hdr.set_size(content.len() as u64);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                tar.append_data(&mut hdr, rel, content).expect("append");
            }
            let enc = tar.into_inner().expect("tar finish");
            enc.finish().expect("gz finish");
        }

        let (base, server) = spawn_http_script(vec![("HTTP/1.1 200 OK\r\n", tgz_buf)]);
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_tgz_binaries_from_url(
            data_dir.path().to_path_buf(),
            "tailscale",
            &["tailscale", "tailscaled"],
            &format!("{base}/tailscale_1.80.0_amd64.tgz"),
            Some("1.80.0".to_owned()),
            32,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            move |url, timeout| {
                let client = client.clone();
                Box::pin(async move {
                    client
                        .get(&url)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| format!("http error: {e}"))
                })
            },
        )
        .await;
        assert_eq!(res["status"], "installed", "res={res}");
        assert_eq!(
            fs::read(data_dir.path().join("bin/tailscale")).unwrap(),
            b"\x7fELF-ts-cli-bin"
        );
        assert_eq!(
            fs::read(data_dir.path().join("bin/tailscaled")).unwrap(),
            b"\x7fELF-ts-daemon-bin"
        );
        let _ = server.join().expect("server thread");

        // Verify Tailscale & FRP metadata parsers on realistic payloads.
        let ts_meta = br#"{"Version":"1.80.2","TarballsVersion":"1.80.2","Tarballs":{"amd64":"tailscale_1.80.2_amd64.tgz","arm64":"tailscale_1.80.2_arm64.tgz"}}"#;
        let (ts_url, ts_ver) = parse_tailscale_tarball_url(ts_meta, "amd64").expect("ts meta");
        assert_eq!(
            ts_url,
            "https://pkgs.tailscale.com/stable/tailscale_1.80.2_amd64.tgz"
        );
        assert_eq!(ts_ver.as_deref(), Some("1.80.2"));

        let frp_meta = br#"{"tag_name":"v0.61.1","assets":[{"name":"frp_0.61.1_linux_amd64.tar.gz","browser_download_url":"https://github.com/fatedier/frp/releases/download/v0.61.1/frp_0.61.1_linux_amd64.tar.gz"}]}"#;
        let (frp_url, frp_ver) =
            parse_frp_release_url(frp_meta, "_linux_amd64.tar.gz").expect("frp meta");
        assert_eq!(
            frp_url,
            "https://github.com/fatedier/frp/releases/download/v0.61.1/frp_0.61.1_linux_amd64.tar.gz"
        );
        assert_eq!(frp_ver.as_deref(), Some("v0.61.1"));
    }

    #[cfg(unix)]
    fn build_test_tgz(entries: &[(&str, &[u8])], trailing_zeros: usize) -> Vec<u8> {
        use flate2::{write::GzEncoder, Compression};
        use tar::{Builder, Header};

        let mut raw_tar = Vec::new();
        {
            let mut tar = Builder::new(&mut raw_tar);
            for (rel, content) in entries {
                let mut hdr = Header::new_gnu();
                hdr.set_size(content.len() as u64);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                tar.append_data(&mut hdr, rel, *content).expect("append");
            }
            tar.finish().expect("tar finish");
        }
        raw_tar.resize(raw_tar.len() + trailing_zeros, 0);

        let mut tgz = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut tgz, Compression::fast());
            enc.write_all(&raw_tar).expect("gz write");
            enc.finish().expect("gz finish");
        }
        tgz
    }

    #[cfg(unix)]
    #[test]
    fn rejects_oversized_tgz_binary_and_stream() {
        let staging = tempfile::tempdir().expect("staging");
        let big_bin = vec![0x90u8; 8192];
        let tgz_big_bin = build_test_tgz(&[("cloudflared", &big_bin)], 0);
        let err = extract_named_binaries_from_tgz_with_limits(
            &tgz_big_bin,
            staging.path(),
            &["cloudflared"],
            4096,
            65536,
        )
        .expect_err("oversized binary must fail");
        assert!(err.contains("size ceiling"), "unexpected err={err}");

        let staging2 = tempfile::tempdir().expect("staging2");
        let padding = vec![0u8; 16384];
        let tgz_big_stream =
            build_test_tgz(&[("cloudflared", b"\x7fELF-ok"), ("pad", &padding)], 0);
        let err = extract_named_binaries_from_tgz_with_limits(
            &tgz_big_stream,
            staging2.path(),
            &["cloudflared"],
            4096,
            4096,
        )
        .expect_err("oversized stream must fail");
        assert!(err.contains("size ceiling"), "unexpected err={err}");

        let staging3 = tempfile::tempdir().expect("staging3");
        let tgz_trailing = build_test_tgz(&[("cloudflared", b"\x7fELF-ok")], 16384);
        let err = extract_named_binaries_from_tgz_with_limits(
            &tgz_trailing,
            staging3.path(),
            &["cloudflared"],
            4096,
            4096,
        )
        .expect_err("oversized trailing gzip zeros must fail");
        assert!(err.contains("size ceiling"), "unexpected err={err}");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_corrupt_trailing_gzip_crc_and_duplicate_target_entries() {
        let mut corrupt_crc = build_test_tgz(&[("cloudflared", b"\x7fELF-ok")], 0);
        let len = corrupt_crc.len();
        corrupt_crc[len - 6] ^= 0xff; // Flip a byte inside the gzip CRC32 trailer.
        let staging = tempfile::tempdir().expect("staging");
        let err = extract_named_binaries_from_tgz(&corrupt_crc, staging.path(), &["cloudflared"])
            .expect_err("corrupt gzip CRC32 must fail");
        assert!(!err.is_empty());
        assert!(!staging.path().join("cloudflared.staged").exists());

        let dup = build_test_tgz(
            &[
                ("a/cloudflared", b"\x7fELF-first"),
                ("b/cloudflared", b"\x7fELF-second"),
            ],
            0,
        );
        let staging2 = tempfile::tempdir().expect("staging2");
        let err = extract_named_binaries_from_tgz(&dup, staging2.path(), &["cloudflared"])
            .expect_err("duplicate target entry must fail");
        assert!(
            err.to_ascii_lowercase().contains("duplicate"),
            "unexpected err={err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cloudflared_tgz_install_rejects_corrupt_trailing_gzip_crc() {
        let mut corrupt = build_test_tgz(&[("cloudflared", b"\x7fELF-ok-payload")], 0);
        let len = corrupt.len();
        corrupt[len - 6] ^= 0xff;
        let (base, server) = spawn_http_script(vec![("HTTP/1.1 200 OK\r\n", corrupt)]);
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_from_url(
            data_dir.path().to_path_buf(),
            &format!("{base}/cloudflared.tgz"),
            true,
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            move |url, timeout| {
                let client = client.clone();
                Box::pin(async move {
                    client
                        .get(&url)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| format!("http error: {e}"))
                })
            },
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(!data_dir.path().join("bin/cloudflared").exists());
        let _ = server.join().expect("server thread");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_corrupt_isize_and_allows_nested_directory_with_matching_name() {
        use flate2::{write::GzEncoder, Compression};
        use tar::{Builder, EntryType, Header};

        let mut corrupt_isize = build_test_tgz(&[("cloudflared", b"\x7fELF-ok")], 0);
        let len = corrupt_isize.len();
        corrupt_isize[len - 1] ^= 0xff;
        let staging = tempfile::tempdir().expect("staging");
        assert!(
            extract_named_binaries_from_tgz(&corrupt_isize, staging.path(), &["cloudflared"])
                .is_err()
        );

        let mut tgz = Vec::new();
        {
            let enc = GzEncoder::new(&mut tgz, Compression::fast());
            let mut tar = Builder::new(enc);
            let mut dir_hdr = Header::new_gnu();
            dir_hdr.set_entry_type(EntryType::Directory);
            dir_hdr.set_size(0);
            dir_hdr.set_mode(0o755);
            dir_hdr.set_cksum();
            tar.append_data(&mut dir_hdr, "cloudflared", io::empty())
                .expect("dir");
            let data = b"\x7fELF-nested";
            let mut file_hdr = Header::new_gnu();
            file_hdr.set_size(data.len() as u64);
            file_hdr.set_mode(0o755);
            file_hdr.set_cksum();
            tar.append_data(&mut file_hdr, "cloudflared/cloudflared", &data[..])
                .expect("file");
            tar.into_inner().expect("tar").finish().expect("gz");
        }
        let staging2 = tempfile::tempdir().expect("staging2");
        let extracted = extract_named_binaries_from_tgz(&tgz, staging2.path(), &["cloudflared"])
            .expect("nested binary must succeed");
        assert_eq!(extracted.len(), 1);
        assert_eq!(fs::read(&extracted[0].1).unwrap(), b"\x7fELF-nested");
    }
}
