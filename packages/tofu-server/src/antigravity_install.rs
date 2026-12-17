//! Install the official personal-host Antigravity CLI without running an installer script.

use std::{
    fs::{self, File},
    future::Future,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};

#[cfg(unix)]
use flate2::read::GzDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use tempfile::{NamedTempFile, TempDir};
use tofu_core_utils::self_update::archive::MAX_EXTRACTED_BYTES;
use tofu_oauth::antigravity::find_cli;
use tofu_oauth::flow_manager::parse_antigravity_release;
use tokio::{io::AsyncWriteExt, time::Instant};

use crate::resource_network::ResourceNetwork;

const MANIFEST_BASE: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
// Existing subscription installation contract in docs/modules/auth_providers_billing.md.
const INSTALL_DEADLINE: Duration = Duration::from_secs(900);
const DOWNLOAD_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MANIFEST_LIMIT: usize = 1024 * 1024;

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

pub(crate) async fn install(data_dir: PathBuf, network: Arc<ResourceNetwork>, owner: u64) -> Value {
    // Once accepted, the host transaction can finish even if the browser closes its view.
    let install = tokio::spawn(async move {
        let prepared = tokio::task::spawn_blocking(move || {
            let Some(platform) = host_platform() else {
                return Ok(None);
            };
            prepare(&data_dir).map(|prep| Some((platform, prep)))
        })
        .await
        .map_err(|_| "install_failed")??;
        let Some((platform, prepared)) = prepared else {
            return Ok(json!({"provider":"antigravity","status":"unsupported"}));
        };
        match prepared {
            Preparation::Existing(executable) => {
                Ok(json!({"provider":"antigravity","status":"already","executable":executable}))
            }
            Preparation::Ready(staging) => {
                fetch_and_publish(platform, staging, |url| {
                    let network = Arc::clone(&network);
                    Box::pin(async move {
                        let client = network
                            .subscription_client(owner)
                            .ok_or("download_failed")?;
                        client
                            .send(&url, |client| client.get(&url))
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
        Ok(Err(reason)) => json!({"provider":"antigravity","status":"failed","reason":reason}),
        Err(_) => json!({"provider":"antigravity","status":"failed","reason":"install_failed"}),
    }
}

fn is_musl_host() -> bool {
    static IS_MUSL: OnceLock<bool> = OnceLock::new();
    *IS_MUSL.get_or_init(|| match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Path::new("/lib/libc.musl-x86_64.so.1").exists(),
        ("linux", "aarch64") => Path::new("/lib/libc.musl-aarch64.so.1").exists(),
        _ => false,
    })
}

fn host_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") if is_musl_host() => Some("linux_amd64_musl"),
        ("linux", "aarch64") if is_musl_host() => Some("linux_arm64_musl"),
        ("linux", "x86_64") => Some("linux_amd64"),
        ("linux", "aarch64") => Some("linux_arm64"),
        ("macos", "x86_64") => Some("darwin_amd64"),
        ("macos", "aarch64") => Some("darwin_arm64"),
        _ => None,
    }
}

fn prepare(data_dir: &Path) -> InstallResult<Preparation> {
    if let Some(existing) = find_cli() {
        return Ok(Preparation::Existing(existing));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or("install_failed")?;
    let bin = home.join(".local/bin");
    prepare_at(data_dir, &bin, find_cli)
}

fn prepare_at(
    data_dir: &Path,
    bin: &Path,
    find_installed: impl FnOnce() -> Option<PathBuf>,
) -> InstallResult<Preparation> {
    fs::create_dir_all(bin).map_err(|_| "install_failed")?;
    // The destination, not the process's data root, determines the shared lock.
    let lock =
        crate::instance_lock::open_lockfile_nofollow(&bin.join(".tofu-antigravity-install.lock"))
            .map_err(|_| "install_failed")?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|_| "install_failed")?;
    if let Some(existing) = find_installed() {
        return Ok(Preparation::Existing(existing));
    }
    let target = bin.join("agy");
    match target.symlink_metadata() {
        Ok(_) => return Err("destination_exists"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("install_failed"),
    }
    let scratch_root = data_dir.join("subscription-install");
    fs::create_dir_all(&scratch_root).map_err(|_| "install_failed")?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("antigravity-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = builder
        .tempdir_in(scratch_root)
        .map_err(|_| "install_failed")?;
    Ok(Preparation::Ready(Staging {
        _lock: lock,
        scratch,
        target,
    }))
}

async fn read_staged_text(path: PathBuf, limit: usize) -> io::Result<String> {
    let bytes = tokio::task::spawn_blocking(move || {
        crate::slide_page_inventory::read_regular_nofollow_bounded(&path, limit as u64)
    })
    .await
    .map_err(io::Error::other)??;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

async fn fetch_and_publish(
    platform: &str,
    staging: Staging,
    fetch: impl Fn(String) -> FetchResponse,
) -> InstallResult<Value> {
    let deadline = Instant::now() + INSTALL_DEADLINE;
    let manifest = staging.scratch.path().join("manifest.json");
    download(
        &fetch,
        format!("{MANIFEST_BASE}/{platform}.json"),
        &manifest,
        deadline,
        Some(MANIFEST_LIMIT),
        "manifest_invalid",
    )
    .await?;
    let raw = read_staged_text(manifest, MANIFEST_LIMIT)
        .await
        .map_err(|_| "manifest_invalid")?;
    let release = parse_antigravity_release(&raw).map_err(|_| "manifest_invalid")?;
    let archive = release.url.ends_with(".tar.gz");
    let payload = staging.scratch.path().join("payload");
    let max_payload = usize::try_from(MAX_EXTRACTED_BYTES).unwrap_or(usize::MAX);
    let actual = download(
        &fetch,
        release.url,
        &payload,
        deadline,
        Some(max_payload),
        "download_failed",
    )
    .await?;
    if actual != release.sha512 {
        return Err("checksum_mismatch");
    }
    tokio::task::spawn_blocking(move || {
        publish(&payload, &staging, archive)?;
        Ok(json!({"provider":"antigravity","status":"installed",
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
    over_limit_error: &'static str,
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
    let mut digest = Sha512::new();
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
            return Err(over_limit_error);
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
    let input = File::open(payload).map_err(|_| "install_failed")?;
    if compressed {
        copy_executable(input, &mut staged)?;
    } else {
        let cap = MAX_EXTRACTED_BYTES.saturating_add(1);
        let copied = io::copy(&mut BufReader::new(input).take(cap), &mut staged)
            .map_err(|_| "install_failed")?;
        if copied > MAX_EXTRACTED_BYTES {
            return Err("install_failed");
        }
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
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|_| "install_failed")?;
    }
    staged.as_file().sync_all().map_err(|_| "install_failed")?;
    fs::hard_link(staged.path(), target).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => "destination_exists",
        _ => "install_failed",
    })
}

#[cfg(unix)]
fn copy_executable(input: File, staged: &mut NamedTempFile) -> InstallResult<()> {
    copy_executable_with_limit(input, staged, MAX_EXTRACTED_BYTES)
}

#[cfg(unix)]
fn copy_executable_with_limit(
    input: File,
    staged: &mut NamedTempFile,
    max_bytes: u64,
) -> InstallResult<()> {
    let stream_cap = max_bytes.saturating_add(1);
    let limited = GzDecoder::new(BufReader::new(input)).take(stream_cap);
    let mut archive = tar::Archive::new(limited);
    let mut found = false;
    let scan_result: InstallResult<()> = (|| {
        for entry in archive.entries().map_err(|_| "archive_invalid")? {
            let mut entry = entry.map_err(|_| "archive_invalid")?;
            if entry.path_bytes().as_ref() == b"antigravity" {
                if found || !entry.header().entry_type().is_file() || entry.size() > max_bytes {
                    return Err("archive_invalid");
                }
                let mut bounded_entry = (&mut entry).take(stream_cap);
                let written =
                    io::copy(&mut bounded_entry, staged).map_err(|_| "archive_invalid")?;
                if written > max_bytes {
                    return Err("archive_invalid");
                }
                found = true;
            }
        }
        Ok(())
    })();
    let mut limited = archive.into_inner();
    if stream_cap.saturating_sub(limited.limit()) > max_bytes {
        return Err("archive_invalid");
    }
    scan_result?;
    let drain_result = io::copy(&mut limited, &mut io::sink());
    if stream_cap.saturating_sub(limited.limit()) > max_bytes {
        return Err("archive_invalid");
    }
    drain_result.map_err(|_| "archive_invalid")?;
    found.then_some(()).ok_or("archive_invalid")
}

#[cfg(not(unix))]
fn copy_executable(_input: File, _staged: &mut NamedTempFile) -> InstallResult<()> {
    Err("archive_invalid")
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod security_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn prepare_at_creates_private_0700_scratch_dir() {
        let root = tempfile::tempdir().expect("tempdir");
        let bin = root.path().join("bin");
        let Preparation::Ready(staging) =
            prepare_at(root.path(), &bin, || None).expect("prepare_at")
        else {
            panic!("expected ready staging");
        };
        let mode = fs::symlink_metadata(staging.scratch.path())
            .expect("scratch metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "antigravity scratch dir must be 0o700");
    }

    #[test]
    fn prepare_at_rejects_symlink_and_fifo_locks() {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;

        for existing in [true, false] {
            let root = tempfile::tempdir().expect("tempdir");
            let bin = root.path().join("bin");
            fs::create_dir_all(&bin).expect("mkdir bin");
            let target = root.path().join("victim");
            if existing {
                fs::write(&target, b"keep").expect("write victim");
            }
            symlink(&target, bin.join(".tofu-antigravity-install.lock")).expect("symlink");
            let mut called = false;
            let err = match prepare_at(root.path(), &bin, || {
                called = true;
                None
            }) {
                Ok(_) => panic!("symlink lock must be rejected (existing={existing})"),
                Err(err) => err,
            };
            assert_eq!(err, "install_failed");
            assert!(!called);
            if existing {
                assert_eq!(fs::read(&target).expect("read victim"), b"keep");
            } else {
                assert!(!target.exists());
            }
        }

        let root = tempfile::tempdir().expect("tempdir");
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).expect("mkdir bin");
        let fifo = bin.join(".tofu-antigravity-install.lock");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let data_dir = root.path().to_path_buf();
        let bin_dir = bin.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let res = prepare_at(&data_dir, &bin_dir, || None).map(|_| ());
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
                panic!("antigravity prepare_at blocked on FIFO lock");
            }
        };
        assert_eq!(res, Err("install_failed"), "FIFO lock must be rejected");
    }

    #[tokio::test]
    async fn read_staged_manifest_rejects_symlink_oversize_and_fifo() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("tempdir");

        let missing = read_staged_text(root.path().join("missing.json"), MANIFEST_LIMIT)
            .await
            .expect_err("missing manifest must return NotFound");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        let target = root.path().join("real.json");
        fs::write(&target, b"{\"version\":\"1.0.0\"}").expect("write target");
        let link = root.path().join("manifest.json");
        symlink(&target, &link).expect("symlink");
        let err = read_staged_text(link, MANIFEST_LIMIT)
            .await
            .expect_err("symlink manifest must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let oversize = root.path().join("oversize.json");
        File::create(&oversize)
            .expect("create oversize")
            .set_len((MANIFEST_LIMIT as u64) + 1)
            .expect("set_len");
        let err = read_staged_text(oversize, MANIFEST_LIMIT)
            .await
            .expect_err("oversize manifest must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let bad_utf8 = root.path().join("bad-utf8.json");
        fs::write(&bad_utf8, [0xff, 0xfe]).expect("write bad utf8");
        let err = read_staged_text(bad_utf8, MANIFEST_LIMIT)
            .await
            .expect_err("invalid utf8 must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let fifo = root.path().join("manifest.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let res = match tokio::time::timeout(
            Duration::from_secs(2),
            read_staged_text(fifo.clone(), MANIFEST_LIMIT),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                #[cfg(target_os = "linux")]
                let _unblock = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                panic!("antigravity manifest read blocked on FIFO");
            }
        };
        assert_eq!(
            res.expect_err("FIFO manifest must be rejected").kind(),
            io::ErrorKind::InvalidData
        );
    }
}
