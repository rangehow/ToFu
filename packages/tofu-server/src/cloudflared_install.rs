//! Safe, atomic official `cloudflared` binary installer through Tofu's shared
//! owner-bound `ResourceNetwork` (outbound proxy aware; zero shell scripts).

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use flate2::read::GzDecoder;
use serde_json::{json, Value};
use tar::Archive;
use tempfile::TempDir;
use tofu_front_host::routes::remote_access::cloudflared_release_download;
use tofu_front_host::routes::remote_access::find_binary;

use crate::resource_network::ResourceNetwork;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_BINARY_BYTES: usize = 128 * 1024 * 1024;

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

    if let Some(existing) = find_binary(&data_dir, "cloudflared") {
        return json!({
            "binary": "cloudflared",
            "status": "already",
            "path": existing.to_string_lossy(),
        });
    }

    let bin_dir = data_dir.join("bin");
    let prepare_res = tokio::task::spawn_blocking({
        let bin_dir = bin_dir.clone();
        move || -> Result<(File, TempDir, PathBuf), String> {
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
            let scratch = tempfile::Builder::new()
                .prefix("cloudflared-")
                .tempdir_in(&bin_dir)
                .map_err(|e| format!("Failed to create staging dir: {e}"))?;
            let target = bin_dir.join("cloudflared");
            Ok((lock, scratch, target))
        }
    })
    .await;

    let (_lock, scratch, target) = match prepare_res {
        Ok(Ok(parts)) => parts,
        Ok(Err(detail)) => {
            return json!({ "binary": "cloudflared", "status": "failed", "detail": detail })
        }
        Err(_) => {
            return json!({ "binary": "cloudflared", "status": "failed", "detail": "Install task failed." })
        }
    };

    let Some(client) = network.client(owner) else {
        return json!({
            "binary": "cloudflared",
            "status": "failed",
            "detail": "Outbound network client unavailable for this owner.",
        });
    };

    let response = match client
        .send(download_url, |http| {
            http.get(download_url)
                .header("user-agent", "Tofu-RemoteAccess/1.0")
                .timeout(DOWNLOAD_TIMEOUT)
        })
        .await
    {
        Ok(resp) if resp.status().is_success() => resp,
        Ok(resp) => {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": format!("Cloudflare release download returned HTTP {}. Configure an outbound proxy in Network Settings if GitHub is blocked.", resp.status().as_u16()),
            })
        }
        Err(_) => {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": "Could not reach GitHub Releases to download cloudflared. Configure an outbound proxy in Settings -> Network, or install cloudflared manually.",
            })
        }
    };

    let mut payload = Vec::new();
    let mut resp = response;
    while let Ok(Some(chunk)) = resp.chunk().await {
        if payload.len().saturating_add(chunk.len()) > MAX_BINARY_BYTES {
            return json!({
                "binary": "cloudflared",
                "status": "failed",
                "detail": "Downloaded binary exceeded safety size ceiling.",
            });
        }
        payload.extend_from_slice(&chunk);
    }
    if payload.len() < 1024 * 1024 {
        return json!({
            "binary": "cloudflared",
            "status": "failed",
            "detail": "Downloaded cloudflared artifact appears truncated.",
        });
    }

    let publish_res = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        let staged = scratch.path().join("cloudflared.staged");
        if is_tgz {
            extract_cloudflared_from_tgz(&payload, &staged)?;
        } else {
            let mut file =
                File::create(&staged).map_err(|e| format!("Failed to write staged binary: {e}"))?;
            file.write_all(&payload)
                .map_err(|e| format!("Failed to flush staged binary: {e}"))?;
            file.sync_all().ok();
        }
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

fn extract_cloudflared_from_tgz(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let gz = GzDecoder::new(bytes);
    let mut archive = Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| format!("Invalid cloudflared tgz archive: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Archive entry error: {e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("Archive path error: {e}"))?;
        if path.file_name().and_then(|n| n.to_str()) == Some("cloudflared") {
            let mut out = File::create(dest)
                .map_err(|e| format!("Failed to create extracted binary: {e}"))?;
            io::copy(&mut entry, &mut out).map_err(|e| format!("Failed to extract binary: {e}"))?;
            out.sync_all().ok();
            return Ok(());
        }
    }
    Err("cloudflared executable not found inside release archive.".to_owned())
}
