//! Install the official OpenCode CLI on the personal host without running an
//! installer script: resolve the latest GitHub release, verify the asset
//! against the release `SHA256SUMS`, extract the single `opencode` binary,
//! and publish it atomically under `~/.opencode/bin` (the directory the
//! official installer uses and Tofu's CLI discovery already searches).

use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

#[cfg(unix)]
use flate2::read::GzDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};
use tofu_knowledge_studio::zip_util::ZipReader;
use tofu_oauth::opencode::find_cli;
use tokio::{io::AsyncWriteExt, time::Instant};

use crate::resource_network::ResourceNetwork;

const LATEST_RELEASE: &str = "https://api.github.com/repos/anomalyco/opencode/releases/latest";
const INSTALL_DEADLINE: Duration = Duration::from_secs(900);
const DOWNLOAD_IO_TIMEOUT: Duration = Duration::from_secs(60);
const RELEASE_LIMIT: usize = 1024 * 1024;
const SUMS_LIMIT: usize = 64 * 1024;

type InstallResult<T> = Result<T, &'static str>;
type FetchResponse = Pin<Box<dyn Future<Output = InstallResult<reqwest::Response>> + Send>>;

struct Staging {
    _lock: File,
    scratch: TempDir,
    target: PathBuf,
}

enum Preparation {
    Existing(PathBuf),
    Ready(Staging),
}

/// The release asset to install for a host platform.
fn asset_for(os: &str, arch: &str, musl: bool, avx2: bool) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some(match (musl, avx2) {
            (true, true) => "opencode-linux-x64-musl.tar.gz",
            (true, false) => "opencode-linux-x64-baseline-musl.tar.gz",
            (false, true) => "opencode-linux-x64.tar.gz",
            (false, false) => "opencode-linux-x64-baseline.tar.gz",
        }),
        ("linux", "aarch64") => Some(if musl {
            "opencode-linux-arm64-musl.tar.gz"
        } else {
            "opencode-linux-arm64.tar.gz"
        }),
        ("macos", "aarch64") => Some("opencode-darwin-arm64.zip"),
        ("macos", "x86_64") => Some(if avx2 {
            "opencode-darwin-x64.zip"
        } else {
            "opencode-darwin-x64-baseline.zip"
        }),
        _ => None,
    }
}

fn host_asset() -> Option<&'static str> {
    let musl = Path::new("/lib/libc.musl-x86_64.so.1").exists()
        || Path::new("/lib/libc.musl-aarch64.so.1").exists();
    #[cfg(target_arch = "x86_64")]
    let avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let avx2 = true;
    asset_for(std::env::consts::OS, std::env::consts::ARCH, musl, avx2)
}

pub(crate) async fn install(data_dir: PathBuf, network: Arc<ResourceNetwork>, owner: u64) -> Value {
    if host_asset().is_none() {
        return json!({"provider":"opencode","status":"unsupported"});
    }
    let install = tokio::spawn(async move {
        let prepared = tokio::task::spawn_blocking(move || prepare(&data_dir))
            .await
            .map_err(|_| "install_failed")??;
        match prepared {
            Preparation::Existing(executable) => {
                Ok(json!({"provider":"opencode","status":"already","executable":executable}))
            }
            Preparation::Ready(staging) => {
                fetch_and_publish(staging, |url| {
                    let network = Arc::clone(&network);
                    Box::pin(async move {
                        let client = network
                            .subscription_client(owner)
                            .ok_or("download_failed")?;
                        client
                            .send(&url, |client| {
                                client
                                    .get(&url)
                                    .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                            })
                            .await
                            .map_err(|_| "download_failed")
                    })
                })
                .await
            }
        }
    })
    .await;
    match install {
        Ok(Ok(result)) => result,
        Ok(Err(reason)) => json!({"provider":"opencode","status":"failed","reason":reason}),
        Err(_) => json!({"provider":"opencode","status":"failed","reason":"install_failed"}),
    }
}

fn prepare(data_dir: &Path) -> InstallResult<Preparation> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or("install_failed")?;
    let bin = home.join(".opencode").join("bin");
    prepare_at(data_dir, &bin, find_cli)
}

fn prepare_at(
    data_dir: &Path,
    bin: &Path,
    find_installed: impl FnOnce() -> Option<PathBuf>,
) -> InstallResult<Preparation> {
    fs::create_dir_all(bin).map_err(|_| "install_failed")?;
    let mut lock_opts = OpenOptions::new();
    lock_opts
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_opts.mode(0o600);
    }
    let lock = lock_opts
        .open(bin.join(".tofu-opencode-install.lock"))
        .map_err(|_| "install_failed")?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|_| "install_failed")?;
    if let Some(existing) = find_installed() {
        return Ok(Preparation::Existing(existing));
    }
    let target = bin.join("opencode");
    match target.symlink_metadata() {
        Ok(_) => return Err("destination_exists"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("install_failed"),
    }
    let scratch_root = data_dir.join("subscription-install");
    fs::create_dir_all(&scratch_root).map_err(|_| "install_failed")?;
    let scratch = tempfile::Builder::new()
        .prefix("opencode-")
        .tempdir_in(scratch_root)
        .map_err(|_| "install_failed")?;
    Ok(Preparation::Ready(Staging {
        _lock: lock,
        scratch,
        target,
    }))
}

fn parse_sha256sums(text: &str, asset: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let name = parts.next()?;
        (name.trim_start_matches('*') == asset && digest.len() == 64)
            .then(|| digest.to_ascii_lowercase())
    })
}

struct ReleaseAsset {
    version: String,
    url: String,
    sums_url: String,
}

async fn fetch_and_publish(
    staging: Staging,
    fetch: impl Fn(String) -> FetchResponse,
) -> InstallResult<Value> {
    let deadline = Instant::now() + INSTALL_DEADLINE;
    let asset_name = host_asset().ok_or("unsupported")?;
    let release_doc = staging.scratch.path().join("release.json");
    download(
        &fetch,
        LATEST_RELEASE.to_owned(),
        &release_doc,
        deadline,
        Some(RELEASE_LIMIT),
    )
    .await?;
    let raw = tokio::fs::read_to_string(&release_doc)
        .await
        .map_err(|_| "release_invalid")?;
    let doc: Value = serde_json::from_str(&raw).map_err(|_| "release_invalid")?;
    let version = doc["tag_name"]
        .as_str()
        .ok_or("release_invalid")?
        .to_owned();
    let assets = doc["assets"].as_array().ok_or("release_invalid")?;
    let find_asset = |name: &str| assets.iter().find(|a| a["name"].as_str() == Some(name));
    let url = find_asset(asset_name)
        .and_then(|a| a["browser_download_url"].as_str())
        .ok_or("release_invalid")?
        .to_owned();
    let sums_url = find_asset("SHA256SUMS")
        .and_then(|a| a["browser_download_url"].as_str())
        .ok_or("release_invalid")?
        .to_owned();
    let release = ReleaseAsset {
        version,
        url,
        sums_url,
    };
    let sums_path = staging.scratch.path().join("SHA256SUMS");
    download(
        &fetch,
        release.sums_url.clone(),
        &sums_path,
        deadline,
        Some(SUMS_LIMIT),
    )
    .await?;
    let sums = tokio::fs::read_to_string(&sums_path)
        .await
        .map_err(|_| "checksum_mismatch")?;
    let expected = parse_sha256sums(&sums, asset_name).ok_or("checksum_mismatch")?;
    let payload = staging.scratch.path().join("payload");
    let actual = download(&fetch, release.url.clone(), &payload, deadline, None).await?;
    if actual != expected {
        return Err("checksum_mismatch");
    }
    let compressed = asset_name.ends_with(".tar.gz");
    tokio::task::spawn_blocking(move || {
        publish(&payload, &staging, compressed)?;
        Ok(json!({"provider":"opencode","status":"installed",
            "executable":staging.target,"version":release.version}))
    })
    .await
    .map_err(|_| "install_failed")?
}

async fn download(
    fetch: &impl Fn(String) -> FetchResponse,
    url: String,
    destination: &Path,
    deadline: Instant,
    limit: Option<usize>,
) -> InstallResult<String> {
    let next_deadline = || (Instant::now() + DOWNLOAD_IO_TIMEOUT).min(deadline);
    if Instant::now() >= deadline {
        return Err("download_timeout");
    }
    let mut response = tokio::time::timeout_at(next_deadline(), fetch(url))
        .await
        .map_err(|_| "download_timeout")??;
    if response.status() != http::StatusCode::OK {
        return Err("download_failed");
    }
    let mut output = tokio::fs::File::create_new(destination)
        .await
        .map_err(|_| "install_failed")?;
    let mut digest = Sha256::new();
    let mut size = 0_usize;
    while let Some(chunk) = tokio::time::timeout_at(next_deadline(), response.chunk())
        .await
        .map_err(|_| "download_timeout")?
        .map_err(|_| "download_failed")?
    {
        if Instant::now() >= deadline {
            return Err("download_timeout");
        }
        size = size.checked_add(chunk.len()).ok_or("download_failed")?;
        if limit.is_some_and(|limit| size > limit) {
            return Err("download_failed");
        }
        tokio::time::timeout_at(deadline, output.write_all(&chunk))
            .await
            .map_err(|_| "download_timeout")?
            .map_err(|_| "install_failed")?;
        digest.update(chunk);
    }
    tokio::time::timeout_at(deadline, output.flush())
        .await
        .map_err(|_| "download_timeout")?
        .map_err(|_| "install_failed")?;
    Ok(format!("{:x}", digest.finalize()))
}

fn publish(payload: &Path, staging: &Staging, compressed: bool) -> InstallResult<()> {
    let target = &staging.target;
    let directory = target.parent().ok_or("install_failed")?;
    let mut staged = NamedTempFile::new_in(directory).map_err(|_| "install_failed")?;
    if compressed {
        copy_executable_tar(payload, &mut staged)?;
    } else {
        copy_executable_zip(payload, &mut staged)?;
    }
    if staged
        .as_file()
        .metadata()
        .map_err(|_| "install_failed")?
        .len()
        == 0
    {
        return Err("install_failed");
    }
    staged.flush().map_err(|_| "install_failed")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|_| "install_failed")?;
    }
    staged.as_file().sync_all().map_err(|_| "install_failed")?;
    fs::hard_link(staged.path(), target).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => "destination_exists",
        _ => "install_failed",
    })
}

fn is_binary_member(path: &[u8]) -> bool {
    path == b"opencode" || path.ends_with(b"/opencode")
}

#[cfg(unix)]
fn copy_executable_tar(payload: &Path, staged: &mut NamedTempFile) -> InstallResult<()> {
    let input = File::open(payload).map_err(|_| "install_failed")?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(input)));
    let mut found = false;
    for entry in archive.entries().map_err(|_| "archive_invalid")? {
        let mut entry = entry.map_err(|_| "archive_invalid")?;
        if is_binary_member(entry.path_bytes().as_ref()) {
            if found || !entry.header().entry_type().is_file() {
                return Err("archive_invalid");
            }
            io::copy(&mut entry, staged).map_err(|_| "archive_invalid")?;
            found = true;
        }
    }
    io::copy(&mut archive.into_inner(), &mut io::sink()).map_err(|_| "archive_invalid")?;
    found.then_some(()).ok_or("archive_invalid")
}

#[cfg(not(unix))]
fn copy_executable_tar(_payload: &Path, _staged: &mut NamedTempFile) -> InstallResult<()> {
    Err("archive_invalid")
}

fn copy_executable_zip(payload: &Path, staged: &mut NamedTempFile) -> InstallResult<()> {
    // Extract in-process with the pure-Rust ZIP reader so tofu-server never
    // spawns an external `unzip` subprocess (enforced by server_binary).
    let file = File::open(payload).map_err(|_| "archive_invalid")?;
    let mut archive = ZipReader::open(file, None, None).map_err(|_| "archive_invalid")?;
    let mut matching_indices = archive
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !entry.is_dir() && is_binary_member(entry.name.as_bytes()))
        .map(|(idx, _)| idx);
    let idx = matching_indices.next().ok_or("archive_invalid")?;
    if matching_indices.next().is_some() {
        return Err("archive_invalid");
    }
    let extracted = archive
        .read_entry_bytes(idx, None)
        .map_err(|_| "archive_invalid")?;
    if extracted.is_empty() {
        return Err("archive_invalid");
    }
    staged.write_all(&extracted).map_err(|_| "install_failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_matrix_covers_supported_hosts() {
        assert_eq!(
            asset_for("linux", "x86_64", false, true),
            Some("opencode-linux-x64.tar.gz")
        );
        assert_eq!(
            asset_for("linux", "x86_64", false, false),
            Some("opencode-linux-x64-baseline.tar.gz")
        );
        assert_eq!(
            asset_for("linux", "x86_64", true, true),
            Some("opencode-linux-x64-musl.tar.gz")
        );
        assert_eq!(
            asset_for("linux", "aarch64", false, true),
            Some("opencode-linux-arm64.tar.gz")
        );
        assert_eq!(
            asset_for("macos", "aarch64", false, true),
            Some("opencode-darwin-arm64.zip")
        );
        assert_eq!(
            asset_for("macos", "x86_64", false, false),
            Some("opencode-darwin-x64-baseline.zip")
        );
        assert_eq!(asset_for("windows", "x86_64", false, true), None);
    }

    #[test]
    fn sha256sums_parsing_requires_exact_asset() {
        let digest = "AB".repeat(32);
        let sums = format!("abc123  other.tar.gz\n{digest}  opencode-linux-x64.tar.gz\n");
        assert_eq!(
            parse_sha256sums(&sums, "opencode-linux-x64.tar.gz").as_deref(),
            Some(digest.to_ascii_lowercase().as_str())
        );
        assert_eq!(parse_sha256sums(&sums, "opencode-missing.tar.gz"), None);
    }

    #[test]
    fn prepare_at_short_circuits_when_cli_exists() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let existing = root.path().join("opencode");
        fs::write(&existing, "x").unwrap();
        match prepare_at(root.path(), &bin, || Some(existing.clone())).unwrap() {
            Preparation::Existing(path) => assert_eq!(path, existing),
            Preparation::Ready(_) => panic!("expected existing"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn tar_publish_extracts_single_binary() {
        let root = tempfile::tempdir().unwrap();
        let payload = root.path().join("payload.tar.gz");
        {
            let file = File::create(&payload).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let data = b"fake-opencode-binary";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            builder
                .append_data(&mut header, "opencode", &data[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        match prepare_at(root.path(), &bin, || None).unwrap() {
            Preparation::Ready(staging) => {
                publish(&payload, &staging, true).unwrap();
                assert_eq!(fs::read(&staging.target).unwrap(), b"fake-opencode-binary");
            }
            Preparation::Existing(_) => panic!("expected ready staging"),
        }
    }

    #[test]
    fn zip_publish_extracts_single_binary_in_process() {
        let root = tempfile::tempdir().unwrap();
        let payload = root.path().join("payload.zip");
        // Build a minimal stored-entry ZIP archive containing `opencode`.
        let data = b"fake-opencode-zip-binary";
        let name = b"opencode";
        let crc = {
            let mut c = 0xffff_ffffu32;
            for &b in data {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        (c >> 1) ^ 0xedb8_8320
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        };
        let mut zip = Vec::new();
        // Local file header
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // stored
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(data);
        let cd_offset = zip.len() as u32;
        // Central directory header
        zip.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(name);
        let cd_size = (zip.len() as u32) - cd_offset;
        // EOCD
        zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        fs::write(&payload, &zip).unwrap();

        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        match prepare_at(root.path(), &bin, || None).unwrap() {
            Preparation::Ready(staging) => {
                publish(&payload, &staging, false).unwrap();
                assert_eq!(
                    fs::read(&staging.target).unwrap(),
                    b"fake-opencode-zip-binary"
                );
            }
            Preparation::Existing(_) => panic!("expected ready staging"),
        }
    }
}
