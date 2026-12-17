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
use sha2::{Digest, Sha256};
#[cfg(unix)]
use tar::Archive;
use tempfile::TempDir;
use tofu_bytes_util::{constant_time_eq, sha256_hex};
#[cfg(unix)]
use tofu_core_utils::self_update::archive::MAX_EXTRACTED_BYTES;
use tofu_front_host::routes::remote_access::{
    cloudflared_release_download, find_binary, frpc_release_asset_suffix, tailscale_static_arch,
    RemoteAccessBinary,
};
use tofu_mcp::network::{NetworkClient, NetworkError};

use crate::resource_network::ResourceNetwork;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_BINARY_BYTES: usize = 160 * 1024 * 1024;
const MIN_BINARY_BYTES: usize = 512 * 1024;
/// Standard HTTP client redirect loop guard (matches `reqwest::redirect::Policy::default`).
const MAX_REDIRECTS: usize = 10;
const TAILSCALE_STABLE_BASE_URL: &str = "https://pkgs.tailscale.com/stable/";
const TAILSCALE_STABLE_INDEX_URL: &str = "https://pkgs.tailscale.com/stable/?mode=json";
const FRP_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/fatedier/frp/releases/latest";
const FRP_CHECKSUMS_ASSET_NAME: &str = "frp_sha256_checksums.txt";
const CLOUDFLARED_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/cloudflare/cloudflared/releases/latest";

type FetchHopFuture = Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>>;

fn make_fetch_hop(
    client: Arc<NetworkClient>,
    accept: Option<&'static str>,
) -> impl Fn(String, Duration) -> FetchHopFuture {
    move |url: String, hop_timeout: Duration| -> FetchHopFuture {
        let client = Arc::clone(&client);
        Box::pin(async move {
            client
                .send(&url, |http| {
                    let req = http
                        .get(&url)
                        .header("user-agent", "Tofu-RemoteAccess/1.0")
                        .timeout(hop_timeout);
                    match accept {
                        Some(value) => req.header("accept", value),
                        None => req,
                    }
                })
                .await
                .map_err(describe_network_error)
        })
    }
}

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

    let fetch_meta = make_fetch_hop(Arc::clone(&client), Some("application/json"));
    let fetch_raw = make_fetch_hop(client, None);

    install_tailscale_from_index(
        data_dir,
        arch,
        TAILSCALE_STABLE_INDEX_URL,
        TAILSCALE_STABLE_BASE_URL,
        MIN_BINARY_BYTES,
        MAX_BINARY_BYTES,
        DOWNLOAD_TIMEOUT,
        false,
        &fetch_meta,
        fetch_raw,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_tailscale_from_index<FM, FR>(
    data_dir: PathBuf,
    arch: &str,
    index_url: &str,
    base_url: &str,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_meta: &FM,
    fetch_raw: FR,
) -> Value
where
    FM: Fn(String, Duration) -> FetchHopFuture,
    FR: Fn(String, Duration) -> FetchHopFuture,
{
    let meta_bytes = match download_raw_bytes(
        index_url,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        allow_insecure_loopback,
        fetch_meta,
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

    let release = match parse_tailscale_release_with_base(
        &meta_bytes,
        arch,
        base_url,
        allow_insecure_loopback,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return json!({
                "binary": "tailscale",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let checksum_bytes = match download_raw_bytes(
        &release.checksum_url,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        allow_insecure_loopback,
        &fetch_raw,
    )
    .await
    {
        Ok(b) => b,
        Err(detail) => {
            return json!({
                "binary": "tailscale",
                "status": "failed",
                "detail": format!("Failed to fetch Tailscale SHA-256 checksum: {detail}"),
            });
        }
    };

    let expected_sha256 = match parse_single_sha256_file(&checksum_bytes, &release.asset_name) {
        Ok(digest) => digest,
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
        &release.tarball_url,
        &expected_sha256,
        release.version,
        min_bytes,
        max_bytes,
        timeout,
        allow_insecure_loopback,
        fetch_raw,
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

    let fetch_meta = make_fetch_hop(Arc::clone(&client), Some("application/vnd.github+json"));
    let fetch_raw = make_fetch_hop(client, None);

    install_frpc_from_api(
        data_dir,
        suffix,
        FRP_LATEST_RELEASE_API_URL,
        MIN_BINARY_BYTES,
        MAX_BINARY_BYTES,
        DOWNLOAD_TIMEOUT,
        false,
        &fetch_meta,
        fetch_raw,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_frpc_from_api<FM, FR>(
    data_dir: PathBuf,
    suffix: &str,
    api_url: &str,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_meta: &FM,
    fetch_raw: FR,
) -> Value
where
    FM: Fn(String, Duration) -> FetchHopFuture,
    FR: Fn(String, Duration) -> FetchHopFuture,
{
    let meta_bytes = match download_raw_bytes(
        api_url,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        allow_insecure_loopback,
        fetch_meta,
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

    let release = match parse_frp_release(&meta_bytes, suffix, allow_insecure_loopback) {
        Ok(v) => v,
        Err(detail) => {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let checksum_bytes = match download_raw_bytes(
        &release.checksum_url,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        allow_insecure_loopback,
        &fetch_raw,
    )
    .await
    {
        Ok(b) => b,
        Err(detail) => {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": format!("Failed to fetch FRP SHA-256 checksums: {detail}"),
            });
        }
    };

    if let Some(expected_sums_sha) = release.expected_checksum_file_sha256.as_deref() {
        let actual_sums_sha = sha256_hex(&checksum_bytes);
        if let Err(detail) = verify_sha256_hex(
            &actual_sums_sha,
            expected_sums_sha,
            FRP_CHECKSUMS_ASSET_NAME,
        ) {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": detail,
            });
        }
    }

    let expected_sha256 = match parse_sha256_checksums_file(&checksum_bytes, &release.asset_name) {
        Ok(digest) => digest,
        Err(detail) => {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    if let Some(api_sha256) = release.expected_asset_sha256.as_deref() {
        if !constant_time_eq(expected_sha256.as_bytes(), api_sha256.as_bytes()) {
            return json!({
                "binary": "frpc",
                "status": "failed",
                "detail": format!(
                    "FRP release checksum for '{}' disagrees with GitHub release asset digest.",
                    release.asset_name
                ),
            });
        }
    }

    install_tgz_binaries_from_url(
        data_dir,
        "frpc",
        &["frpc"],
        &release.tarball_url,
        &expected_sha256,
        release.version,
        min_bytes,
        max_bytes,
        timeout,
        allow_insecure_loopback,
        fetch_raw,
    )
    .await
}

#[derive(Debug, PartialEq, Eq)]
struct TailscaleRelease {
    asset_name: String,
    tarball_url: String,
    checksum_url: String,
    version: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct FrpRelease {
    asset_name: String,
    tarball_url: String,
    checksum_url: String,
    expected_asset_sha256: Option<String>,
    expected_checksum_file_sha256: Option<String>,
    version: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct CloudflaredRelease {
    download_url: String,
    expected_sha256: String,
}

fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '?', '#'])
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn asset_name_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let name = parsed.path_segments()?.next_back()?.trim();
    is_safe_asset_filename(name).then(|| name.to_owned())
}

fn normalize_sha256_hex(raw: &str) -> Option<String> {
    if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(raw.to_ascii_lowercase())
    } else {
        None
    }
}

fn verify_sha256_hex(actual_raw: &str, expected_raw: &str, label: &str) -> Result<(), String> {
    let expected = normalize_sha256_hex(expected_raw)
        .ok_or_else(|| format!("Expected SHA-256 checksum for {label} is missing or malformed."))?;
    let actual = normalize_sha256_hex(actual_raw)
        .ok_or_else(|| format!("Computed SHA-256 checksum for {label} is malformed."))?;
    if !constant_time_eq(actual.as_bytes(), expected.as_bytes()) {
        return Err(format!(
            "SHA-256 checksum mismatch for {label} (expected {expected}, got {actual})."
        ));
    }
    Ok(())
}

fn parse_github_asset_digest(asset: &Value, asset_name: &str) -> Result<Option<String>, String> {
    let Some(value) = asset.get("digest") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let raw = value.as_str().ok_or_else(|| {
        format!("Release metadata contains non-string digest for '{asset_name}'.")
    })?;
    let hex = raw.strip_prefix("sha256:").ok_or_else(|| {
        format!("Release metadata digest for '{asset_name}' is not a SHA-256 digest.")
    })?;
    let normalized = normalize_sha256_hex(hex).ok_or_else(|| {
        format!("Release metadata contains malformed SHA-256 digest for '{asset_name}'.")
    })?;
    Ok(Some(normalized))
}

fn parse_single_sha256_file(bytes: &[u8], expected_asset: &str) -> Result<String, String> {
    if !is_safe_asset_filename(expected_asset) {
        return Err("Invalid expected asset filename for SHA-256 verification.".to_owned());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| format!("SHA-256 checksum file for '{expected_asset}' is not valid UTF-8."))?;
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(line) = lines.next() else {
        return Err(format!(
            "SHA-256 checksum file for '{expected_asset}' is empty."
        ));
    };
    if lines.next().is_some() {
        return Err(format!(
            "SHA-256 checksum file for '{expected_asset}' contains multiple entries."
        ));
    }
    let mut parts = line.split_whitespace();
    let Some(digest_raw) = parts.next() else {
        return Err(format!(
            "SHA-256 checksum file for '{expected_asset}' is empty."
        ));
    };
    if let Some(name_raw) = parts.next() {
        if parts.next().is_some() {
            return Err(format!(
                "SHA-256 checksum file for '{expected_asset}' is malformed."
            ));
        }
        let entry_name = name_raw.strip_prefix('*').unwrap_or(name_raw);
        if entry_name != expected_asset {
            return Err(format!(
                "SHA-256 checksum file targets '{entry_name}', expected '{expected_asset}'."
            ));
        }
    }
    normalize_sha256_hex(digest_raw).ok_or_else(|| {
        format!("SHA-256 checksum file for '{expected_asset}' contains a malformed digest.")
    })
}

fn parse_sha256_checksums_file(bytes: &[u8], expected_asset: &str) -> Result<String, String> {
    if !is_safe_asset_filename(expected_asset) {
        return Err("Invalid expected asset filename for SHA-256 verification.".to_owned());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "SHA-256 checksums file is not valid UTF-8.".to_owned())?;
    let mut matched: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(digest_raw) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            if digest_raw.strip_prefix('*').unwrap_or(digest_raw) == expected_asset {
                return Err(format!(
                    "SHA-256 checksums file has malformed entry for '{expected_asset}'."
                ));
            }
            continue;
        };
        let entry_name = name_raw.strip_prefix('*').unwrap_or(name_raw);
        if entry_name != expected_asset {
            continue;
        }
        if parts.next().is_some() {
            return Err(format!(
                "SHA-256 checksums file has malformed entry for '{expected_asset}'."
            ));
        }
        let normalized = normalize_sha256_hex(digest_raw).ok_or_else(|| {
            format!("SHA-256 checksums file has malformed digest for '{expected_asset}'.")
        })?;
        if matched.is_some() {
            return Err(format!(
                "SHA-256 checksums file contains duplicate entries for '{expected_asset}'."
            ));
        }
        matched = Some(normalized);
    }
    matched.ok_or_else(|| {
        format!("SHA-256 checksums file is missing an entry for '{expected_asset}'.")
    })
}

fn parse_tailscale_release_with_base(
    meta_bytes: &[u8],
    arch: &str,
    base_url: &str,
    allow_insecure_loopback: bool,
) -> Result<TailscaleRelease, String> {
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
    if !is_safe_asset_filename(raw) {
        return Err("Tailscale release index contains an invalid tarball filename.".to_owned());
    }
    let base = reqwest::Url::parse(base_url)
        .map_err(|_| "Invalid Tailscale release base URL.".to_owned())?;
    let resolved = base
        .join(raw)
        .map_err(|_| "Invalid Tailscale tarball URL.".to_owned())?;
    // `pkgs.tailscale.com/stable/?mode=json` omits embedded digests; Tailscale publishes the
    // canonical SHA-256 hex file alongside each tarball at `<tarball>.sha256`.
    let checksum_url = base
        .join(&format!("{raw}.sha256"))
        .map_err(|_| "Invalid Tailscale checksum URL.".to_owned())?;
    if resolved.origin() != base.origin() || checksum_url.origin() != base.origin() {
        return Err("Tailscale release index resolved outside the release origin.".to_owned());
    }
    validate_redirect_url(&resolved, allow_insecure_loopback)?;
    validate_redirect_url(&checksum_url, allow_insecure_loopback)?;
    Ok(TailscaleRelease {
        asset_name: raw.to_owned(),
        tarball_url: resolved.as_str().to_owned(),
        checksum_url: checksum_url.as_str().to_owned(),
        version,
    })
}

fn parse_frp_release(
    meta_bytes: &[u8],
    suffix: &str,
    allow_insecure_loopback: bool,
) -> Result<FrpRelease, String> {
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
    let mut asset_matches = assets.iter().filter(|a| {
        a.get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.starts_with("frp_") && n.ends_with(suffix))
    });
    let asset = asset_matches
        .next()
        .ok_or_else(|| format!("FRP release missing archive matching '{suffix}'."))?;
    if asset_matches.next().is_some() {
        return Err(format!(
            "FRP release metadata contains multiple archives matching '{suffix}'."
        ));
    }
    let asset_name = asset
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_safe_asset_filename(s))
        .ok_or_else(|| "FRP release asset has an invalid filename.".to_owned())?;
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("FRP release archive '{asset_name}' missing download URL."))?;
    let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid FRP asset URL.".to_owned())?;
    validate_redirect_url(&parsed, allow_insecure_loopback)?;
    let expected_asset_sha256 = parse_github_asset_digest(asset, asset_name)?;

    let mut sums_matches = assets
        .iter()
        .filter(|a| a.get("name").and_then(Value::as_str) == Some(FRP_CHECKSUMS_ASSET_NAME));
    let sums_asset = sums_matches.next().ok_or_else(|| {
        format!(
            "FRP release metadata missing official checksums asset '{FRP_CHECKSUMS_ASSET_NAME}'."
        )
    })?;
    if sums_matches.next().is_some() {
        return Err(format!(
            "FRP release metadata contains duplicate checksums asset '{FRP_CHECKSUMS_ASSET_NAME}'."
        ));
    }
    let sums_url_raw = sums_asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "FRP release checksums asset '{FRP_CHECKSUMS_ASSET_NAME}' missing download URL."
            )
        })?;
    let sums_url =
        reqwest::Url::parse(sums_url_raw).map_err(|_| "Invalid FRP checksums URL.".to_owned())?;
    validate_redirect_url(&sums_url, allow_insecure_loopback)?;
    let expected_checksum_file_sha256 =
        parse_github_asset_digest(sums_asset, FRP_CHECKSUMS_ASSET_NAME)?;

    Ok(FrpRelease {
        asset_name: asset_name.to_owned(),
        tarball_url: parsed.as_str().to_owned(),
        checksum_url: sums_url.as_str().to_owned(),
        expected_asset_sha256,
        expected_checksum_file_sha256,
        version,
    })
}

/// Parse the pinned `browser_download_url` and SHA-256 digest from the GitHub Releases API JSON.
///
/// `cloudflare/cloudflared` publishes no `.sha256` sidecar asset, and its markdown release body
/// hashes do not match the published macOS `.tgz` archives; GitHub's `assets[].digest` records
/// the SHA-256 of the exact uploaded release asset bytes, and pulling both URL and digest from
/// the same release response avoids `/releases/latest/download` TOCTOU skew.
fn parse_cloudflared_release(
    meta_bytes: &[u8],
    asset_name: &str,
    allow_insecure_loopback: bool,
) -> Result<CloudflaredRelease, String> {
    if !is_safe_asset_filename(asset_name) {
        return Err("Invalid expected cloudflared asset filename.".to_owned());
    }
    let doc: Value = serde_json::from_slice(meta_bytes)
        .map_err(|_| "Cloudflare GitHub release API returned malformed JSON.".to_owned())?;
    let assets = doc
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "Cloudflare release metadata missing assets list.".to_owned())?;
    let mut matches = assets
        .iter()
        .filter(|a| a.get("name").and_then(Value::as_str) == Some(asset_name));
    let asset = matches
        .next()
        .ok_or_else(|| format!("Cloudflare release missing asset '{asset_name}'."))?;
    if matches.next().is_some() {
        return Err(format!(
            "Cloudflare release metadata contains duplicate asset '{asset_name}'."
        ));
    }
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Cloudflare release asset '{asset_name}' missing download URL."))?;
    let parsed =
        reqwest::Url::parse(url).map_err(|_| "Invalid cloudflared asset URL.".to_owned())?;
    validate_redirect_url(&parsed, allow_insecure_loopback)?;
    let expected_sha256 = parse_github_asset_digest(asset, asset_name)?.ok_or_else(|| {
        format!("Cloudflare release metadata missing SHA-256 digest for '{asset_name}'.")
    })?;
    Ok(CloudflaredRelease {
        download_url: parsed.as_str().to_owned(),
        expected_sha256,
    })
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

fn open_install_lock(path: &Path) -> io::Result<File> {
    crate::instance_lock::open_lockfile_nofollow(path)
}

fn write_staged_binary(staged: &Path, payload: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(staged)
        .map_err(|e| format!("Failed to write staged binary: {e}"))?;
    if let Err(e) = file.write_all(payload) {
        drop(file);
        let _ = fs::remove_file(staged);
        return Err(format!("Failed to flush staged binary: {e}"));
    }
    file.sync_all().ok();
    Ok(())
}

fn create_staging_dir(bin_dir: &Path, prefix: &str) -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(bin_dir)
}

#[allow(clippy::too_many_arguments)]
async fn install_tgz_binaries_from_url<F>(
    data_dir: PathBuf,
    label: &'static str,
    binary_names: &'static [&'static str],
    initial_url: &str,
    expected_sha256: &str,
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
            let lock = open_install_lock(&bin_dir.join(format!(".{label}-install.lock")))
                .map_err(|e| format!("Failed to open install lock: {e}"))?;
            fs2::FileExt::lock_exclusive(&lock)
                .map_err(|e| format!("Another installation is in progress: {e}"))?;
            if binary_names.iter().all(|name| bin_dir.join(name).is_file()) {
                return Ok(None);
            }
            let scratch = create_staging_dir(&bin_dir, &format!("{label}-"))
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
        expected_sha256,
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

    let Some(asset_name) = asset_name_from_url(download_url) else {
        return json!({
            "binary": "cloudflared",
            "status": "failed",
            "detail": "Invalid cloudflared release download URL.",
        });
    };

    let fetch_meta = make_fetch_hop(Arc::clone(&client), Some("application/vnd.github+json"));
    let fetch_raw = make_fetch_hop(client, None);

    install_cloudflared_from_api(
        data_dir,
        &asset_name,
        is_tgz,
        CLOUDFLARED_LATEST_RELEASE_API_URL,
        MIN_BINARY_BYTES,
        MAX_BINARY_BYTES,
        DOWNLOAD_TIMEOUT,
        false,
        &fetch_meta,
        fetch_raw,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_cloudflared_from_api<FM, FR>(
    data_dir: PathBuf,
    asset_name: &str,
    is_tgz: bool,
    api_url: &str,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_meta: &FM,
    fetch_raw: FR,
) -> Value
where
    FM: Fn(String, Duration) -> FetchHopFuture,
    FR: Fn(String, Duration) -> FetchHopFuture,
{
    let meta_bytes = match download_raw_bytes(
        api_url,
        MAX_METADATA_BYTES,
        METADATA_TIMEOUT,
        allow_insecure_loopback,
        fetch_meta,
    )
    .await
    {
        Ok(b) => b,
        Err(detail) => {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    let release = match parse_cloudflared_release(&meta_bytes, asset_name, allow_insecure_loopback)
    {
        Ok(v) => v,
        Err(detail) => {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": detail,
            });
        }
    };

    install_from_url(
        data_dir,
        &release.download_url,
        is_tgz,
        &release.expected_sha256,
        min_bytes,
        max_bytes,
        timeout,
        allow_insecure_loopback,
        fetch_raw,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_from_url<F>(
    data_dir: PathBuf,
    initial_url: &str,
    is_tgz: bool,
    expected_sha256: &str,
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
            let lock = open_install_lock(&bin_dir.join(".cloudflared-install.lock"))
                .map_err(|e| format!("Failed to open install lock: {e}"))?;
            fs2::FileExt::lock_exclusive(&lock)
                .map_err(|e| format!("Another installation is in progress: {e}"))?;
            // Re-check after acquiring exclusive lock in case a concurrent install just succeeded.
            if target.is_file() {
                return Ok(None);
            }
            let scratch = create_staging_dir(&bin_dir, "cloudflared-")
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
        expected_sha256,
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
            write_staged_binary(&staged, &payload)?;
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

#[allow(clippy::too_many_arguments)]
async fn download_release_bytes<F>(
    initial_url: &str,
    is_tgz: bool,
    expected_sha256: &str,
    min_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    allow_insecure_loopback: bool,
    fetch_hop: &F,
) -> Result<Vec<u8>, String>
where
    F: Fn(String, Duration) -> FetchHopFuture,
{
    let expected_sha256 = normalize_sha256_hex(expected_sha256)
        .ok_or_else(|| "Expected SHA-256 checksum is missing or malformed.".to_owned())?;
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
    let mut hasher = Sha256::new();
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
                hasher.update(&chunk);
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
    let actual_sha256 = format!("{:x}", hasher.finalize());
    verify_sha256_hex(
        &actual_sha256,
        &expected_sha256,
        "downloaded release artifact",
    )?;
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
        spawn_http_with_base(move |_| responses)
    }

    fn spawn_http_with_base<F>(build: F) -> (String, std::thread::JoinHandle<Vec<String>>)
    where
        F: FnOnce(&str) -> Vec<(&'static str, Vec<u8>)>,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let base = format!("http://{addr}");
        let responses = build(&base);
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
        let expected_sha = sha256_hex(&fake_elf);
        let result = install_from_url(
            data_dir.path().to_path_buf(),
            &initial_url,
            false,
            &expected_sha,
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
        let dummy_sha = "0".repeat(64);
        let err = download_release_bytes(
            &format!("{base}/loop"),
            false,
            &dummy_sha,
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
        let dummy_sha = "0".repeat(64);
        let err = download_release_bytes(
            &format!("{base}/cloudflared"),
            false,
            &dummy_sha,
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

        let tgz_sha = sha256_hex(&tgz_buf);
        let (base, server) = spawn_http_script(vec![("HTTP/1.1 200 OK\r\n", tgz_buf)]);
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_tgz_binaries_from_url(
            data_dir.path().to_path_buf(),
            "tailscale",
            &["tailscale", "tailscaled"],
            &format!("{base}/tailscale_1.80.0_amd64.tgz"),
            &tgz_sha,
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
        let ts_rel =
            parse_tailscale_release_with_base(ts_meta, "amd64", TAILSCALE_STABLE_BASE_URL, false)
                .expect("ts meta");
        assert_eq!(ts_rel.asset_name, "tailscale_1.80.2_amd64.tgz");
        assert_eq!(
            ts_rel.tarball_url,
            "https://pkgs.tailscale.com/stable/tailscale_1.80.2_amd64.tgz"
        );
        assert_eq!(
            ts_rel.checksum_url,
            "https://pkgs.tailscale.com/stable/tailscale_1.80.2_amd64.tgz.sha256"
        );
        assert_eq!(ts_rel.version.as_deref(), Some("1.80.2"));

        let frp_meta = br#"{"tag_name":"v0.72.1","assets":[{"name":"frp_0.72.1_linux_amd64.tar.gz","browser_download_url":"https://github.com/fatedier/frp/releases/download/v0.72.1/frp_0.72.1_linux_amd64.tar.gz","digest":"sha256:2cd1ea94ad059d457d52a74a5346fa7807ed196187405e834f5547df20ee4394"},{"name":"frp_sha256_checksums.txt","browser_download_url":"https://github.com/fatedier/frp/releases/download/v0.72.1/frp_sha256_checksums.txt"}]}"#;
        let frp_rel = parse_frp_release(frp_meta, "_linux_amd64.tar.gz", false).expect("frp meta");
        assert_eq!(frp_rel.asset_name, "frp_0.72.1_linux_amd64.tar.gz");
        assert_eq!(
            frp_rel.tarball_url,
            "https://github.com/fatedier/frp/releases/download/v0.72.1/frp_0.72.1_linux_amd64.tar.gz"
        );
        assert_eq!(
            frp_rel.checksum_url,
            "https://github.com/fatedier/frp/releases/download/v0.72.1/frp_sha256_checksums.txt"
        );
        assert_eq!(
            frp_rel.expected_asset_sha256.as_deref(),
            Some("2cd1ea94ad059d457d52a74a5346fa7807ed196187405e834f5547df20ee4394")
        );
        assert_eq!(frp_rel.version.as_deref(), Some("v0.72.1"));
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
        let corrupt_sha = sha256_hex(&corrupt);
        let (base, server) = spawn_http_script(vec![("HTTP/1.1 200 OK\r\n", corrupt)]);
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_from_url(
            data_dir.path().to_path_buf(),
            &format!("{base}/cloudflared.tgz"),
            true,
            &corrupt_sha,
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

    fn test_fetcher(client: reqwest::Client) -> impl Fn(String, Duration) -> FetchHopFuture {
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
        }
    }

    #[test]
    fn frp_release_without_checksum_asset_and_tailscale_traversal_are_rejected() {
        let frp_no_sums = br#"{"tag_name":"v0.72.1","assets":[{"name":"frp_0.72.1_linux_amd64.tar.gz","browser_download_url":"https://github.com/fatedier/frp/releases/download/v0.72.1/frp_0.72.1_linux_amd64.tar.gz"}]}"#;
        assert!(
            parse_frp_release(frp_no_sums, "_linux_amd64.tar.gz", false).is_err(),
            "FRP release missing frp_sha256_checksums.txt must fail closed"
        );

        let ts_traversal =
            br#"{"Version":"1.106.6","Tarballs":{"amd64":"../evil/tailscale_1.106.6_amd64.tgz"}}"#;
        assert!(
            parse_tailscale_release_with_base(
                ts_traversal,
                "amd64",
                TAILSCALE_STABLE_BASE_URL,
                false
            )
            .is_err(),
            "Tailscale tarball name with path traversal must fail closed"
        );
    }

    #[test]
    fn sha256_parsers_and_verifier_enforce_exact_hex_and_filename() {
        let upper = "A1".repeat(32);
        let lower = upper.to_ascii_lowercase();
        let other = "b2".repeat(32);

        assert_eq!(
            normalize_sha256_hex(&upper).as_deref(),
            Some(lower.as_str())
        );
        assert_eq!(
            normalize_sha256_hex(&lower).as_deref(),
            Some(lower.as_str())
        );
        for bad in ["", "abc", &"a".repeat(63), &"a".repeat(65), &"g".repeat(64)] {
            assert_eq!(normalize_sha256_hex(bad), None, "bad={bad}");
        }
        assert!(verify_sha256_hex(&lower, &upper, "bin").is_ok());
        assert!(verify_sha256_hex(&lower, &other, "bin").is_err());
        assert!(verify_sha256_hex(&lower, "not-hex", "bin").is_err());

        // Tailscale single-file `.sha256` parser (bare hex and `sha256sum` line).
        let asset = "tailscale_1.106.6_amd64.tgz";
        assert_eq!(
            parse_single_sha256_file(format!("{upper}\n").as_bytes(), asset).expect("bare hex"),
            lower
        );
        assert_eq!(
            parse_single_sha256_file(format!("{upper}  {asset}\r\n").as_bytes(), asset)
                .expect("named hex"),
            lower
        );
        assert_eq!(
            parse_single_sha256_file(format!("{lower} *{asset}").as_bytes(), asset)
                .expect("binary marker"),
            lower
        );
        let bad_ts_cases = [
            b"".to_vec(),
            b"   \n".to_vec(),
            b"\xff\xfe".to_vec(),
            b"short-hex".to_vec(),
            format!("{lower}  tailscale_1.106.6_arm64.tgz").into_bytes(),
            format!("{lower}  **{asset}").into_bytes(),
            format!("{lower}  {asset} extra").into_bytes(),
            format!("{lower}\n{other}\n").into_bytes(),
        ];
        for bad in &bad_ts_cases {
            assert!(
                parse_single_sha256_file(bad, asset).is_err(),
                "expected rejection for tailscale checksum: {:?}",
                String::from_utf8_lossy(bad)
            );
        }

        // FRP multi-line `frp_sha256_checksums.txt` parser.
        let frp_asset = "frp_0.72.1_linux_amd64.tar.gz";
        let sums = format!("{other}  frp_0.72.1_linux_arm64.tar.gz\r\n{upper}  *{frp_asset}\r\n");
        assert_eq!(
            parse_sha256_checksums_file(sums.as_bytes(), frp_asset).expect("frp entry"),
            lower
        );
        let bad_frp_cases = [
            b"".to_vec(),
            b"\xff\xfe".to_vec(),
            format!("{lower}  frp_0.72.1_linux_arm64.tar.gz\n").into_bytes(),
            format!("{lower}  evil-{frp_asset}\n").into_bytes(),
            format!("{lower}  {frp_asset}.sig\n").into_bytes(),
            format!("{lower}  sub/{frp_asset}\n").into_bytes(),
            format!("{lower}  **{frp_asset}\n").into_bytes(),
            format!("not-hex  {frp_asset}\n{lower}  {frp_asset}\n").into_bytes(),
            format!("{frp_asset}\n{lower}  {frp_asset}\n").into_bytes(),
            format!("{lower}  {frp_asset} extra\n").into_bytes(),
            format!("{lower}  {frp_asset}\n{lower}  {frp_asset}\n").into_bytes(),
        ];
        for bad in &bad_frp_cases {
            assert!(
                parse_sha256_checksums_file(bad, frp_asset).is_err(),
                "expected rejection for frp checksums: {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn release_metadata_parsers_reject_missing_malformed_or_mismatched_entries() {
        let digest = "C3".repeat(32);
        let digest_lower = digest.to_ascii_lowercase();

        for (os, arch, expected_name) in [
            ("linux", "x86_64", "cloudflared-linux-amd64"),
            ("linux", "aarch64", "cloudflared-linux-arm64"),
            ("macos", "x86_64", "cloudflared-darwin-amd64.tgz"),
            ("macos", "aarch64", "cloudflared-darwin-arm64.tgz"),
        ] {
            let (url, _) = cloudflared_release_download(os, arch).expect("supported platform");
            assert_eq!(asset_name_from_url(url).as_deref(), Some(expected_name));
        }

        // Cloudflared parser.
        let cf_ok = json!({
            "body": format!("cloudflared-linux-amd64: {}\ncloudflared-darwin-arm64.tgz: {}\n", "11".repeat(32), "22".repeat(32)),
            "assets": [{
                "name": "cloudflared-linux-amd64",
                "browser_download_url": "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64",
                "digest": format!("sha256:{digest}"),
            }]
        })
        .to_string();
        let parsed = parse_cloudflared_release(cf_ok.as_bytes(), "cloudflared-linux-amd64", false)
            .expect("valid cloudflared release");
        assert_eq!(parsed.expected_sha256, digest_lower);
        assert!(
            parse_cloudflared_release(cf_ok.as_bytes(), "cloudflared-linux-arm64", false).is_err()
        );

        for bad_cf in [
            json!({"assets": [{"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64"}]}),
            json!({"assets": [{"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64", "digest": null}]}),
            json!({"assets": [{"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64", "digest": "md5:1234"}]}),
            json!({"assets": [{"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64", "digest": format!("sha256: {digest}")}]}),
            json!({"assets": [{"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64", "digest": "sha256:zzz"}]}),
            json!({"assets": [{"name": "cloudflared-linux-amd64", "browser_download_url": "http://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64", "digest": format!("sha256:{digest}")}]}),
            json!({"assets": [
                {"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/a", "digest": format!("sha256:{digest}")},
                {"name": "cloudflared-linux-amd64", "browser_download_url": "https://github.com/b", "digest": format!("sha256:{digest}")},
            ]}),
        ] {
            let bytes = bad_cf.to_string().into_bytes();
            assert!(
                parse_cloudflared_release(&bytes, "cloudflared-linux-amd64", false).is_err(),
                "expected cloudflared rejection for {bad_cf}"
            );
        }

        // Tailscale parser rejects external/query/nested/traversal filenames.
        for bad_name in [
            "../other.tgz",
            "sub/tailscale_1.tgz",
            "tailscale_1.tgz?sig=1",
            "https://evil.example/tailscale_1.tgz",
            "",
        ] {
            let ts = json!({"Tarballs": {"amd64": bad_name}}).to_string();
            assert!(
                parse_tailscale_release_with_base(
                    ts.as_bytes(),
                    "amd64",
                    TAILSCALE_STABLE_BASE_URL,
                    false
                )
                .is_err(),
                "expected tailscale rejection for {bad_name}"
            );
        }

        // FRP parser rejects malformed digest, non-HTTPS checksum URL, and duplicate checksum asset.
        for bad_frp in [
            json!({"assets": [
                {"name": "frp_0.72.1_linux_amd64.tar.gz", "browser_download_url": "https://github.com/a", "digest": "sha256:bad"},
                {"name": "frp_sha256_checksums.txt", "browser_download_url": "https://github.com/s"},
            ]}),
            json!({"assets": [
                {"name": "frp_0.72.1_linux_amd64.tar.gz", "browser_download_url": "https://github.com/a"},
                {"name": "frp_sha256_checksums.txt", "browser_download_url": "http://github.com/s"},
            ]}),
            json!({"assets": [
                {"name": "frp_0.72.1_linux_amd64.tar.gz", "browser_download_url": "https://github.com/a"},
                {"name": "frp_sha256_checksums.txt", "browser_download_url": "https://github.com/s1"},
                {"name": "frp_sha256_checksums.txt", "browser_download_url": "https://github.com/s2"},
            ]}),
        ] {
            let bytes = bad_frp.to_string().into_bytes();
            assert!(
                parse_frp_release(&bytes, "_linux_amd64.tar.gz", false).is_err(),
                "expected frp rejection for {bad_frp}"
            );
        }
    }

    #[tokio::test]
    async fn cloudflared_api_install_verifies_sha256_and_rejects_tampering_or_missing_digest() {
        let mut fake_elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
        fake_elf.resize(2048, 0x90);
        let good_sha = sha256_hex(&fake_elf);

        // 1. Valid release digest passes and installs.
        let elf_ok = fake_elf.clone();
        let sha_ok = good_sha.clone();
        let (base, server) = spawn_http_with_base(move |base| {
            let api = json!({
                "assets": [{
                    "name": "cloudflared-linux-amd64",
                    "browser_download_url": format!("{base}/dl/cloudflared-linux-amd64"),
                    "digest": format!("sha256:{sha_ok}"),
                }]
            })
            .to_string()
            .into_bytes();
            vec![
                ("HTTP/1.1 200 OK\r\n", api),
                (
                    "HTTP/1.1 302 Found\r\nLocation: http://{ADDR}/cdn/cloudflared-linux-amd64\r\n",
                    Vec::new(),
                ),
                ("HTTP/1.1 200 OK\r\n", elf_ok),
            ]
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_cloudflared_from_api(
            data_dir.path().to_path_buf(),
            "cloudflared-linux-amd64",
            false,
            &format!("{base}/releases/latest"),
            1024,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "installed", "res={res}");
        assert_eq!(
            fs::read(data_dir.path().join("bin/cloudflared")).expect("installed"),
            fake_elf
        );
        assert_eq!(
            server.join().expect("server"),
            vec![
                "/releases/latest",
                "/dl/cloudflared-linux-amd64",
                "/cdn/cloudflared-linux-amd64",
            ]
        );

        // 2. Tampered 1-byte binary is rejected before installing.
        let mut tampered = fake_elf;
        tampered[128] ^= 0x01;
        let sha_expected = good_sha;
        let (base, server) = spawn_http_with_base(move |base| {
            let api = json!({
                "assets": [{
                    "name": "cloudflared-linux-amd64",
                    "browser_download_url": format!("{base}/dl/cloudflared-linux-amd64"),
                    "digest": format!("sha256:{sha_expected}"),
                }]
            })
            .to_string()
            .into_bytes();
            vec![
                ("HTTP/1.1 200 OK\r\n", api),
                ("HTTP/1.1 200 OK\r\n", tampered),
            ]
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_cloudflared_from_api(
            data_dir.path().to_path_buf(),
            "cloudflared-linux-amd64",
            false,
            &format!("{base}/releases/latest"),
            1024,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(
            res["detail"]
                .as_str()
                .unwrap_or("")
                .contains("SHA-256 checksum mismatch"),
            "res={res}"
        );
        assert!(!data_dir.path().join("bin/cloudflared").exists());
        let _ = server.join().expect("server");

        // 3. Missing digest fails closed before downloading the binary.
        let (base, server) = spawn_http_with_base(|base| {
            let api = json!({
                "assets": [{
                    "name": "cloudflared-linux-amd64",
                    "browser_download_url": format!("{base}/dl/cloudflared-linux-amd64"),
                }]
            })
            .to_string()
            .into_bytes();
            vec![("HTTP/1.1 200 OK\r\n", api)]
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_cloudflared_from_api(
            data_dir.path().to_path_buf(),
            "cloudflared-linux-amd64",
            false,
            &format!("{base}/releases/latest"),
            1024,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(!data_dir.path().join("bin/cloudflared").exists());
        assert_eq!(server.join().expect("server"), vec!["/releases/latest"]);

        // 4. Empty or malformed expected digest rejects before making any HTTP call.
        for bad_sha in ["", "not-a-digest", &"a".repeat(63)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_ref = Arc::clone(&calls);
            let err = download_release_bytes(
                "https://github.com/cloudflare/cloudflared/releases/download/2026.12.1/cloudflared-linux-amd64",
                false,
                bad_sha,
                16,
                MAX_BINARY_BYTES,
                Duration::from_secs(5),
                false,
                &move |_, _| {
                    calls_ref.fetch_add(1, Ordering::Relaxed);
                    Box::pin(async { Err("unexpected fetch".to_owned()) })
                },
            )
            .await
            .expect_err("malformed expected digest must fail closed");
            assert!(err.contains("missing or malformed"), "err={err}");
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tailscale_index_install_verifies_sha256_and_fails_closed() {
        let tgz = build_test_tgz(
            &[
                ("tailscale_1.106.6_amd64/tailscale", b"\x7fELF-ts"),
                ("tailscale_1.106.6_amd64/tailscaled", b"\x7fELF-tsd"),
            ],
            0,
        );
        let good_sha = sha256_hex(&tgz);
        let index_body = json!({
            "Version": "1.106.6",
            "Tarballs": {"amd64": "tailscale_1.106.6_amd64.tgz"}
        })
        .to_string()
        .into_bytes();

        // 1. Valid `.sha256` sidecar passes.
        let (base, server) = spawn_http_script(vec![
            ("HTTP/1.1 200 OK\r\n", index_body.clone()),
            ("HTTP/1.1 200 OK\r\n", good_sha.as_bytes().to_vec()),
            ("HTTP/1.1 200 OK\r\n", tgz.clone()),
        ]);
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_tailscale_from_index(
            data_dir.path().to_path_buf(),
            "amd64",
            &format!("{base}/stable/?mode=json"),
            &format!("{base}/stable/"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "installed", "res={res}");
        assert_eq!(
            fs::read(data_dir.path().join("bin/tailscale")).expect("ts"),
            b"\x7fELF-ts"
        );
        assert_eq!(
            fs::read(data_dir.path().join("bin/tailscaled")).expect("tsd"),
            b"\x7fELF-tsd"
        );
        assert_eq!(
            server.join().expect("server"),
            vec![
                "/stable/?mode=json",
                "/stable/tailscale_1.106.6_amd64.tgz.sha256",
                "/stable/tailscale_1.106.6_amd64.tgz",
            ]
        );

        // 2. Tampered 1-byte archive is rejected before extraction/install.
        let mut tampered = tgz;
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        let (base, server) = spawn_http_script(vec![
            ("HTTP/1.1 200 OK\r\n", index_body.clone()),
            ("HTTP/1.1 200 OK\r\n", good_sha.as_bytes().to_vec()),
            ("HTTP/1.1 200 OK\r\n", tampered),
        ]);
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_tailscale_from_index(
            data_dir.path().to_path_buf(),
            "amd64",
            &format!("{base}/stable/?mode=json"),
            &format!("{base}/stable/"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(
            res["detail"]
                .as_str()
                .unwrap_or("")
                .contains("SHA-256 checksum mismatch"),
            "res={res}"
        );
        assert!(!data_dir.path().join("bin/tailscale").exists());
        assert!(!data_dir.path().join("bin/tailscaled").exists());
        let _ = server.join().expect("server");

        // 3. Missing `.sha256` (404) and mismatched filename both fail closed before downloading `.tgz`.
        for (head, body) in [
            ("HTTP/1.1 404 Not Found\r\n", Vec::new()),
            (
                "HTTP/1.1 200 OK\r\n",
                format!("{good_sha}  tailscale_1.106.6_arm64.tgz\n").into_bytes(),
            ),
        ] {
            let (base, server) = spawn_http_script(vec![
                ("HTTP/1.1 200 OK\r\n", index_body.clone()),
                (head, body),
            ]);
            let data_dir = tempfile::tempdir().expect("tempdir");
            let client = no_redirect_client();
            let res = install_tailscale_from_index(
                data_dir.path().to_path_buf(),
                "amd64",
                &format!("{base}/stable/?mode=json"),
                &format!("{base}/stable/"),
                16,
                MAX_BINARY_BYTES,
                Duration::from_secs(10),
                true,
                &test_fetcher(client.clone()),
                test_fetcher(client),
            )
            .await;
            assert_eq!(res["status"], "failed", "res={res}");
            assert!(!data_dir.path().join("bin/tailscale").exists());
            assert_eq!(
                server.join().expect("server"),
                vec![
                    "/stable/?mode=json",
                    "/stable/tailscale_1.106.6_amd64.tgz.sha256",
                ]
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn frpc_api_install_verifies_checksums_and_fails_closed() {
        let tgz = build_test_tgz(&[("frp_0.72.1_linux_amd64/frpc", b"\x7fELF-frpc")], 0);
        let good_sha = sha256_hex(&tgz);
        let sums = format!("{good_sha}  frp_0.72.1_linux_amd64.tar.gz\n").into_bytes();
        let sums_sha = sha256_hex(&sums);

        let make_api = |base: &str, asset_digest: Option<&str>, sums_digest: Option<&str>| {
            json!({
                "tag_name": "v0.72.1",
                "assets": [
                    {
                        "name": "frp_0.72.1_linux_amd64.tar.gz",
                        "browser_download_url": format!("{base}/dl/frp_0.72.1_linux_amd64.tar.gz"),
                        "digest": asset_digest,
                    },
                    {
                        "name": "frp_sha256_checksums.txt",
                        "browser_download_url": format!("{base}/dl/frp_sha256_checksums.txt"),
                        "digest": sums_digest,
                    },
                ]
            })
            .to_string()
            .into_bytes()
        };

        // 1. Valid checksums file + matching API digest passes.
        let asset_dig = format!("sha256:{good_sha}");
        let sums_dig = format!("sha256:{sums_sha}");
        let (base, server) = spawn_http_with_base({
            let sums = sums.clone();
            let tgz = tgz.clone();
            let asset_dig = asset_dig.clone();
            let sums_dig = sums_dig.clone();
            move |base| {
                vec![
                    (
                        "HTTP/1.1 200 OK\r\n",
                        make_api(base, Some(&asset_dig), Some(&sums_dig)),
                    ),
                    ("HTTP/1.1 200 OK\r\n", sums),
                    ("HTTP/1.1 200 OK\r\n", tgz),
                ]
            }
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_frpc_from_api(
            data_dir.path().to_path_buf(),
            "_linux_amd64.tar.gz",
            &format!("{base}/releases/latest"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "installed", "res={res}");
        assert_eq!(
            fs::read(data_dir.path().join("bin/frpc")).expect("frpc"),
            b"\x7fELF-frpc"
        );
        let _ = server.join().expect("server");

        // 2. Tampered 1-byte archive rejected before install.
        let mut tampered = tgz;
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        let (base, server) = spawn_http_with_base({
            let sums = sums.clone();
            let asset_dig = asset_dig.clone();
            let sums_dig = sums_dig.clone();
            move |base| {
                vec![
                    (
                        "HTTP/1.1 200 OK\r\n",
                        make_api(base, Some(&asset_dig), Some(&sums_dig)),
                    ),
                    ("HTTP/1.1 200 OK\r\n", sums),
                    ("HTTP/1.1 200 OK\r\n", tampered),
                ]
            }
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_frpc_from_api(
            data_dir.path().to_path_buf(),
            "_linux_amd64.tar.gz",
            &format!("{base}/releases/latest"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(
            res["detail"]
                .as_str()
                .unwrap_or("")
                .contains("SHA-256 checksum mismatch"),
            "res={res}"
        );
        assert!(!data_dir.path().join("bin/frpc").exists());
        let _ = server.join().expect("server");

        // 3. Disagreement between API digest and `frp_sha256_checksums.txt` fails closed.
        let wrong_dig = format!("sha256:{}", "d4".repeat(32));
        let (base, server) = spawn_http_with_base({
            let sums = sums.clone();
            let sums_dig = sums_dig.clone();
            move |base| {
                vec![
                    (
                        "HTTP/1.1 200 OK\r\n",
                        make_api(base, Some(&wrong_dig), Some(&sums_dig)),
                    ),
                    ("HTTP/1.1 200 OK\r\n", sums),
                ]
            }
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_frpc_from_api(
            data_dir.path().to_path_buf(),
            "_linux_amd64.tar.gz",
            &format!("{base}/releases/latest"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(!data_dir.path().join("bin/frpc").exists());
        assert_eq!(
            server.join().expect("server"),
            vec!["/releases/latest", "/dl/frp_sha256_checksums.txt"]
        );

        // 4. Tampered `frp_sha256_checksums.txt` (fails checksum-file API digest) fails closed.
        let mut tampered_sums = sums;
        tampered_sums[0] ^= 0x01;
        let (base, server) = spawn_http_with_base(move |base| {
            vec![
                (
                    "HTTP/1.1 200 OK\r\n",
                    make_api(base, Some(&asset_dig), Some(&sums_dig)),
                ),
                ("HTTP/1.1 200 OK\r\n", tampered_sums),
            ]
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_frpc_from_api(
            data_dir.path().to_path_buf(),
            "_linux_amd64.tar.gz",
            &format!("{base}/releases/latest"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(!data_dir.path().join("bin/frpc").exists());
        assert_eq!(
            server.join().expect("server"),
            vec!["/releases/latest", "/dl/frp_sha256_checksums.txt"]
        );

        // 5. Missing/mismatched filename in `frp_sha256_checksums.txt` fails closed.
        let wrong_name_sums = format!("{good_sha}  frp_0.72.1_linux_arm64.tar.gz\n").into_bytes();
        let (base, server) = spawn_http_with_base(move |base| {
            vec![
                ("HTTP/1.1 200 OK\r\n", make_api(base, None, None)),
                ("HTTP/1.1 200 OK\r\n", wrong_name_sums),
            ]
        });
        let data_dir = tempfile::tempdir().expect("tempdir");
        let client = no_redirect_client();
        let res = install_frpc_from_api(
            data_dir.path().to_path_buf(),
            "_linux_amd64.tar.gz",
            &format!("{base}/releases/latest"),
            16,
            MAX_BINARY_BYTES,
            Duration::from_secs(10),
            true,
            &test_fetcher(client.clone()),
            test_fetcher(client),
        )
        .await;
        assert_eq!(res["status"], "failed", "res={res}");
        assert!(!data_dir.path().join("bin/frpc").exists());
        assert_eq!(
            server.join().expect("server"),
            vec!["/releases/latest", "/dl/frp_sha256_checksums.txt"]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn install_paths_reject_symlink_locks_and_use_private_modes() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::Mutex;

        let dummy_sha = "0".repeat(64);
        let abort_fetch =
            |_, _| -> FetchHopFuture { Box::pin(async { Err("stop-after-prepare".to_owned()) }) };

        // 1. Pre-planted dangling and existing symlinks at both lock paths are rejected.
        for (is_tgz, label, lock_name) in [
            (false, "cloudflared", ".cloudflared-install.lock"),
            (true, "frpc", ".frpc-install.lock"),
        ] {
            for existing_target in [false, true] {
                let data_dir = tempfile::tempdir().expect("tempdir");
                let bin_dir = data_dir.path().join("bin");
                fs::create_dir_all(&bin_dir).expect("mkdir bin");
                let target = data_dir.path().join("victim.lock");
                if existing_target {
                    fs::write(&target, b"keep").expect("write target");
                }
                symlink(&target, bin_dir.join(lock_name)).expect("symlink lock");
                let res = if is_tgz {
                    install_tgz_binaries_from_url(
                        data_dir.path().to_path_buf(),
                        label,
                        &["frpc"],
                        "http://127.0.0.1:1/asset.tar.gz",
                        &dummy_sha,
                        None,
                        16,
                        1024,
                        Duration::from_secs(5),
                        true,
                        abort_fetch,
                    )
                    .await
                } else {
                    install_from_url(
                        data_dir.path().to_path_buf(),
                        "http://127.0.0.1:1/cloudflared",
                        false,
                        &dummy_sha,
                        16,
                        1024,
                        Duration::from_secs(5),
                        true,
                        abort_fetch,
                    )
                    .await
                };
                assert_eq!(res["status"], "failed", "symlink lock must fail: {res}");
                assert!(
                    res["detail"]
                        .as_str()
                        .is_some_and(|d| d.contains("install lock")),
                    "expected install lock failure for {lock_name} (existing={existing_target}): {res}"
                );
                if existing_target {
                    assert_eq!(fs::read(&target).expect("read victim"), b"keep");
                } else {
                    assert!(
                        !target.exists(),
                        "dangling symlink target must not be created for {lock_name}"
                    );
                }
            }
        }

        // 2. Fresh installs create 0o600 lock files and 0o700 staging directories.
        for (is_tgz, label, lock_name, prefix) in [
            (
                false,
                "cloudflared",
                ".cloudflared-install.lock",
                "cloudflared-",
            ),
            (true, "frpc", ".frpc-install.lock", "frpc-"),
        ] {
            let data_dir = tempfile::tempdir().expect("tempdir");
            let bin_dir = data_dir.path().join("bin");
            let observed = Arc::new(Mutex::new(None::<(u32, u32)>));
            let inspect_bin = bin_dir.clone();
            let inspect_out = Arc::clone(&observed);
            let inspect_fetch = move |_, _| -> FetchHopFuture {
                let lock_mode = fs::symlink_metadata(inspect_bin.join(lock_name))
                    .expect("lock metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                let stage_mode = fs::read_dir(&inspect_bin)
                    .expect("read bin_dir")
                    .filter_map(Result::ok)
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.starts_with(prefix))
                    })
                    .map(|entry| {
                        fs::symlink_metadata(entry.path())
                            .expect("stage metadata")
                            .permissions()
                            .mode()
                            & 0o777
                    })
                    .expect("live staging directory must exist during fetch");
                *inspect_out.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((lock_mode, stage_mode));
                Box::pin(async { Err("stop-after-prepare".to_owned()) })
            };
            let res = if is_tgz {
                install_tgz_binaries_from_url(
                    data_dir.path().to_path_buf(),
                    label,
                    &["frpc"],
                    "http://127.0.0.1:1/asset.tar.gz",
                    &dummy_sha,
                    None,
                    16,
                    1024,
                    Duration::from_secs(5),
                    true,
                    inspect_fetch,
                )
                .await
            } else {
                install_from_url(
                    data_dir.path().to_path_buf(),
                    "http://127.0.0.1:1/cloudflared",
                    false,
                    &dummy_sha,
                    16,
                    1024,
                    Duration::from_secs(5),
                    true,
                    inspect_fetch,
                )
                .await
            };
            assert_eq!(res["status"], "failed", "expected aborted fetch: {res}");
            let (lock_mode, stage_mode) = observed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .expect("fetch hook observed staging dir");
            assert_eq!(lock_mode, 0o600, "{lock_name} must be 0o600");
            assert_eq!(stage_mode, 0o700, "{prefix}* staging dir must be 0o700");
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_install_lock_rejects_fifo_without_blocking() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join(".cloudflared-install.lock");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(open_install_lock(&fifo_clone).map(|_| ()));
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
                panic!("open_install_lock blocked on FIFO");
            }
        };
        assert!(res.is_err(), "FIFO install lock must be rejected");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn install_from_url_refuses_preexisting_staged_file_and_symlink() {
        use std::os::unix::fs::symlink;

        let mut payload = b"\x7fELF".to_vec();
        payload.resize(64, b'B');
        let digest = sha256_hex(&payload);
        let client = no_redirect_client();

        for kind in ["regular", "symlink", "dangling"] {
            let (base, server) = spawn_http_script(vec![("HTTP/1.1 200 OK\r\n", payload.clone())]);
            let data_dir = tempfile::tempdir().expect("tempdir");
            let bin_dir = data_dir.path().join("bin");
            let victim = data_dir.path().join("victim");
            if kind == "symlink" {
                fs::write(&victim, b"victim").expect("write victim");
            }

            let inner = test_fetcher(client.clone());
            let plant_bin = bin_dir.clone();
            let plant_victim = victim.clone();
            let fetch = move |url: String, timeout: Duration| -> FetchHopFuture {
                let scratch_dir = fs::read_dir(&plant_bin)
                    .expect("read bin_dir")
                    .filter_map(Result::ok)
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.starts_with("cloudflared-"))
                    })
                    .expect("staging dir must exist")
                    .path();
                let staged = scratch_dir.join("cloudflared.staged");
                match kind {
                    "regular" => fs::write(&staged, b"existing").expect("write staged"),
                    "symlink" | "dangling" => symlink(&plant_victim, &staged).expect("symlink"),
                    _ => unreachable!(),
                }
                inner(url, timeout)
            };

            let res = install_from_url(
                data_dir.path().to_path_buf(),
                &format!("{base}/cloudflared"),
                false,
                &digest,
                16,
                1024,
                Duration::from_secs(5),
                true,
                fetch,
            )
            .await;
            let _ = server.join();

            assert_eq!(
                res["status"], "failed",
                "pre-existing staged {kind} must fail: {res}"
            );
            assert!(
                res["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("Failed to write staged binary")),
                "unexpected detail for {kind}: {res}"
            );
            assert!(!bin_dir.join("cloudflared").exists());
            if kind == "symlink" {
                assert_eq!(fs::read(&victim).expect("read victim"), b"victim");
            } else if kind == "dangling" {
                assert!(!victim.exists());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_staged_binary_uses_mode_0600_and_refuses_existing() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let staged = dir.path().join("cloudflared.staged");
        write_staged_binary(&staged, b"\x7fELFpayload").expect("fresh staged write");
        let mode = fs::symlink_metadata(&staged)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "staged binary must be created 0o600");
        assert_eq!(fs::read(&staged).expect("read staged"), b"\x7fELFpayload");

        assert!(
            write_staged_binary(&staged, b"overwrite").is_err(),
            "existing regular file must not be overwritten"
        );
        assert_eq!(fs::read(&staged).expect("read staged"), b"\x7fELFpayload");

        let victim = dir.path().join("victim");
        fs::write(&victim, b"keep").expect("write victim");
        let link = dir.path().join("link.staged");
        symlink(&victim, &link).expect("symlink");
        assert!(
            write_staged_binary(&link, b"overwrite").is_err(),
            "existing symlink must not be followed"
        );
        assert_eq!(fs::read(&victim).expect("read victim"), b"keep");
    }
}
