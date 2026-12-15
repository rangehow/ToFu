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
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(unix)]
use flate2::read::GzDecoder;
use serde_json::{json, Value};
#[cfg(unix)]
use tar::Archive;
use tempfile::TempDir;
use tofu_front_host::routes::remote_access::{cloudflared_release_download, find_binary};
use tofu_mcp::network::NetworkError;

use crate::resource_network::ResourceNetwork;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_BINARY_BYTES: usize = 128 * 1024 * 1024;
const MIN_BINARY_BYTES: usize = 1024 * 1024;
/// Standard HTTP client redirect loop guard (matches `reqwest::redirect::Policy::default`).
const MAX_REDIRECTS: usize = 10;

type FetchHopFuture = Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>>;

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

    // Re-check after acquiring exclusive lock in case a concurrent install just succeeded.
    if target.is_file() {
        return json!({
            "binary": "cloudflared",
            "status": "already",
            "path": target.to_string_lossy(),
        });
    }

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
        let is_loopback = parsed_ip.is_some_and(|ip| ip.is_loopback())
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
        Some(IpAddr::V4(ip)) => {
            if !is_public_ipv4(ip) {
                return Err("Refused cloudflared redirect to a non-public IP address.".to_owned());
            }
        }
        Some(IpAddr::V6(ip)) => {
            if !is_public_ipv6(ip) {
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

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let shared_cgnat = a == 100 && (64..=127).contains(&b);
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !shared_cgnat
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let unique_local = (seg0 & 0xfe00) == 0xfc00;
    let link_local = (seg0 & 0xffc0) == 0xfe80;
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !unique_local
        && !link_local
        && IpAddr::V6(ip) != IpAddr::V6(Ipv6Addr::UNSPECIFIED)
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

#[cfg(unix)]
fn extract_cloudflared_from_tgz(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let gz = GzDecoder::new(bytes);
    let mut archive = Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| format!("Invalid cloudflared tgz archive: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Archive entry error: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("Archive path error: {e}"))?;
        if path.file_name().and_then(|n| n.to_str()) == Some("cloudflared") {
            let mut out = File::create(dest)
                .map_err(|e| format!("Failed to create extracted binary: {e}"))?;
            let written = io::copy(&mut entry, &mut out)
                .map_err(|e| format!("Failed to extract binary: {e}"))?;
            if written == 0 {
                return Err("Extracted cloudflared executable is empty.".to_owned());
            }
            out.sync_all().ok();
            return Ok(());
        }
    }
    Err("cloudflared executable not found inside release archive.".to_owned())
}

#[cfg(not(unix))]
fn extract_cloudflared_from_tgz(_bytes: &[u8], _dest: &Path) -> Result<(), String> {
    Err("tgz cloudflared extraction is not supported on this platform.".to_owned())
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
        ];
        for raw in blocked_urls {
            let parsed = reqwest::Url::parse(raw).expect("parse");
            assert!(
                validate_redirect_url(&parsed, false).is_err(),
                "expected blocked URL: {raw}"
            );
        }
    }
}
