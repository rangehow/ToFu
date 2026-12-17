//! The resident's owner-scoped, serial GitHub inbox and outbox worker.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_channels_router::channels::github_inbox::GitHubInbox;
use tofu_channels_router::channels::github_sender::{
    GitHubOutbound, GitHubOutbox, GitHubRequest, GitHubRequestError, GitHubResponse, GitHubToken,
    GitHubVault,
};
use tofu_storage_client::{read_connection_file, StorageV2Client};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::callback::BindingCalls;

use super::native::NativeNetworkBinding;
use super::{NetworkClient, NetworkError};

struct Outbound {
    binding: Arc<NativeNetworkBinding>,
    network: NetworkClient,
    vault: Arc<GitHubVault>,
    runtime: Handle,
    stop: CancellationToken,
}

fn deferred(retry_after_ms: Option<i64>) -> GitHubRequestError {
    GitHubRequestError::NotSubmitted { retry_after_ms }
}

impl GitHubOutbound for Outbound {
    fn request(&self, request: GitHubRequest<'_>) -> Result<GitHubResponse, GitHubRequestError> {
        self.exchange(request, None, false)
    }

    fn get_conditional(
        &self,
        request: GitHubRequest<'_>,
        condition: Option<(&str, &str)>,
    ) -> Result<GitHubResponse, GitHubRequestError> {
        self.exchange(request, condition, true)
    }
}

impl Outbound {
    fn exchange(
        &self,
        request: GitHubRequest<'_>,
        condition: Option<(&str, &str)>,
        polling: bool,
    ) -> Result<GitHubResponse, GitHubRequestError> {
        if self.stop.is_cancelled() {
            return Err(deferred(None));
        }
        self.runtime.block_on(async {
            let url = request.url.as_str();
            let exchange = self.network.send_authorized(
                url,
                || self.authorize(&request),
                |client, token| {
                    let request_builder = match request.body {
                        Some(body) => client.post(url).json(body),
                        None => client.get(url),
                    };
                    let request_builder = match condition {
                        Some((name, value)) if !value.is_empty() => {
                            request_builder.header(name, value)
                        }
                        _ => request_builder,
                    };
                    let request_builder = if polling {
                        request_builder.timeout(Duration::from_millis(
                            tofu_channels_router::channels::github::account_probe_request_timeout_ms(),
                        ))
                    } else {
                        request_builder
                    };
                    request_builder
                        .bearer_auth(token.as_str())
                        .header("Accept", "application/vnd.github+json")
                        .header("X-GitHub-Api-Version", request.api_version)
                        .header("User-Agent", "ToFu")
                },
            );
            let result = tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Err(GitHubRequestError::Ambiguous),
                result = exchange => result,
            };
            let response = match result {
                Ok(response) => response,
                Err(error) if error.is_connect() || matches!(error, NetworkError::Authority(_)) => {
                    let delay = self
                        .binding
                        .ask(
                            "network.recovery_delay",
                            json!({"url": url, "scope": "global"}),
                        )
                        .await
                        .ok()
                        .and_then(|value| value["delay_ms"].as_i64());
                    return Err(deferred(delay));
                }
                Err(_) => return Err(GitHubRequestError::Ambiguous),
            };
            let status = i64::from(response.status().as_u16());
            let headers: HashMap<_, _> = response
                .headers()
                .iter()
                .filter_map(|(key, value)| Some((key.as_str().into(), value.to_str().ok()?.into())))
                .collect();
            let bytes = read_response_body(response, &self.stop).await?;
            let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            Ok(GitHubResponse {
                status,
                body,
                headers,
            })
        })
    }
}

impl Outbound {
    async fn authorize(&self, request: &GitHubRequest<'_>) -> Result<GitHubToken, NetworkError> {
        let error = || NetworkError::Authority("GitHub account is unavailable".into());
        let vault = self.vault.clone();
        let stop = self.stop.clone();
        let (configured, resolved) = oneshot::channel();
        let owner_id = request.owner_id;
        let credential_name = request.credential_name.to_owned();
        let github_user_id = request.github_user_id.to_owned();
        let api_base_url = request.api_base_url.clone();
        let url = request.url.clone();
        std::thread::Builder::new()
            .name("tofu-github-credential".into())
            .spawn(move || {
                if stop.is_cancelled() {
                    return;
                }
                let result = vault.resolve(&GitHubRequest {
                    owner_id,
                    credential_name: &credential_name,
                    github_user_id: &github_user_id,
                    api_base_url: &api_base_url,
                    url: &url,
                    api_version: "",
                    body: None,
                });
                let _ = configured.send(result);
            })
            .map_err(|_| error())?;
        resolved
            .await
            .map_err(|_| error())?
            .map_err(|_| error())?
            .ok_or_else(error)
    }
}

/// Mount configuration remains available if the storage authority is
/// temporarily unavailable while the child starts.
pub(crate) struct GitHubMount {
    owner: u64,
    storage_path: PathBuf,
    config_dir: PathBuf,
    binding: Arc<NativeNetworkBinding>,
    state: Mutex<MountState>,
}

#[derive(Default)]
struct MountState {
    closed: bool,
    worker: Option<Arc<GitHubWorker>>,
}

impl GitHubMount {
    pub(crate) fn new(
        owner: u64,
        storage_path: PathBuf,
        config_dir: PathBuf,
        binding: Arc<NativeNetworkBinding>,
    ) -> Self {
        let result = Self {
            owner,
            storage_path,
            config_dir,
            binding,
            state: Mutex::new(MountState::default()),
        };
        let _ = result.wake();
        result
    }

    pub(crate) fn wake(&self) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if state.closed {
            return Err(std::io::Error::other("GitHub outbox is stopping"));
        }
        if state.worker.is_none() {
            state.worker = Some(Arc::new(GitHubWorker::start(
                self.owner,
                &self.storage_path,
                &self.config_dir,
                self.binding.clone(),
            )?));
        }
        state.worker.as_ref().expect("mounted worker").wake();
        Ok(())
    }

    pub(crate) async fn pending_delivery_plan(
        &self,
        append_observations: bool,
    ) -> std::io::Result<Value> {
        let client = {
            let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state
                .worker
                .as_ref()
                .map(|worker| worker.storage.clone())
                .ok_or_else(|| std::io::Error::other("Channel worker unavailable"))?
        };
        let data_dir = self
            .config_dir
            .parent()
            .ok_or_else(|| std::io::Error::other("Channel config has no data root"))?;
        let router_home = data_dir.join("router").join(self.owner.to_string());
        let (done, wait) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("tofu-channel-delivery-plan".into())
            .spawn(move || {
                let result = match router_home.canonicalize() {
                    Ok(path) if append_observations => {
                        super::channel_observation::append(&client, &path.to_string_lossy())
                            .map_err(|_| {
                                std::io::Error::other("Channel observation mailbox unavailable")
                            })
                    }
                    Ok(path) => tofu_channels_router::channels::pending_delivery::plan(
                        &client,
                        &path.to_string_lossy(),
                    )
                    .map_err(|_| std::io::Error::other("Pending channel delivery unavailable")),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound && append_observations =>
                    {
                        Ok(json!({"observationReceipts":0}))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Ok(json!({"state":"router_unavailable","plans":[]}))
                    }
                    Err(error) => Err(error),
                };
                let _ = done.send(result);
            })?;
        let result = wait.await;
        worker
            .join()
            .map_err(|_| std::io::Error::other("Channel planner terminated"))?;
        result.map_err(|_| std::io::Error::other("Channel plan unavailable"))?
    }

    pub(crate) async fn close(&self) {
        let worker = {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.closed = true;
            state.worker.take()
        };
        if let Some(worker) = worker {
            worker.close().await;
        }
    }
}

struct GitHubWorker {
    storage: Arc<StorageV2Client>,
    wake: Arc<Notify>,
    stop: CancellationToken,
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl GitHubWorker {
    fn start(
        owner: u64,
        storage_path: &Path,
        config_dir: &Path,
        binding: Arc<NativeNetworkBinding>,
    ) -> std::io::Result<Self> {
        let config = read_connection_file(storage_path).map_err(std::io::Error::other)?;
        if config.owner_id != owner {
            return Err(std::io::Error::other(
                "GitHub outbox storage owner mismatch",
            ));
        }
        let client = Arc::new(
            StorageV2Client::new(config)
                .map_err(|_| std::io::Error::other("GitHub outbox storage session unavailable"))?,
        );
        client.install_credential_redaction(config_dir);
        let stop = CancellationToken::new();
        let outbound = Arc::new(Outbound {
            network: binding.exact_client(Some("global".into())),
            binding,
            vault: Arc::new(GitHubVault::new(client.clone(), config_dir)),
            runtime: Handle::current(),
            stop: stop.clone(),
        });
        let inbox = Arc::new(GitHubInbox::new(client.clone(), outbound.clone()));
        let outbox = Arc::new(GitHubOutbox::new(client.clone(), outbound));
        let wake = Arc::new(Notify::new());
        let task = tokio::spawn(worker(outbox, inbox, Arc::clone(&wake), stop.clone()));
        wake.notify_one();
        Ok(Self {
            storage: client,
            wake,
            stop,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    pub(crate) async fn close(&self) {
        self.stop.cancel();
        let task = self.task.lock().await.take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

async fn worker(
    outbox: Arc<GitHubOutbox>,
    inbox: Arc<GitHubInbox>,
    wake: Arc<Notify>,
    stop: CancellationToken,
) {
    let mut retry_at = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = wake.notified() => (),
            _ = until(retry_at) => (),
        }
        let (done, running) = oneshot::channel();
        let outbox = outbox.clone();
        let inbox = inbox.clone();
        let active = stop.clone();
        let thread = std::thread::Builder::new()
            .name("tofu-github-outbox".into())
            .spawn(move || {
                let result = outbox.run_pass_while(|| !active.is_cancelled());
                let poll = inbox.run_pass(|| !active.is_cancelled());
                let _ = done.send((result, poll));
            });
        let Ok(thread) = thread else { continue };
        let result = running.await;
        let _ = thread.join();
        let Ok((result, poll)) = result else { break };
        let outbox_retry = match result {
            Ok(report) => report.retry_at_ms,
            Err(error) => error
                .retry_after_ms
                .filter(|delay| *delay > 0)
                .and_then(|delay| {
                    i64::try_from(delay)
                        .ok()
                        .map(|delay| unix_ms().saturating_add(delay))
                }),
        };
        retry_at = outbox_retry.into_iter().chain(poll.ok().flatten()).min();
    }
}

async fn until(at: Option<i64>) {
    if let Some(at) = at {
        let wait = u64::try_from(at.saturating_sub(unix_ms()).max(0)).unwrap_or(u64::MAX);
        tokio::time::sleep(Duration::from_millis(wait)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

async fn read_response_body(
    mut response: reqwest::Response,
    stop: &CancellationToken,
) -> Result<Vec<u8>, GitHubRequestError> {
    // Reuse `tofu-mcp`'s 16 MiB retained-document ceiling (matching
    // `MAX_AUXILIARY_RESPONSE_BYTES` and fitting a full `per_page=100`
    // GitHub comment page) so unbounded upstream bodies fail closed.
    let max_bytes = crate::result::MCP_MAX_RETAINED_DOCUMENT_BYTES;
    if response
        .content_length()
        .is_some_and(|len| len > u64::try_from(max_bytes).unwrap_or(u64::MAX))
    {
        return Err(GitHubRequestError::Ambiguous);
    }
    let mut bytes = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err(GitHubRequestError::Ambiguous),
            result = response.chunk() => result.map_err(|_| GitHubRequestError::Ambiguous)?,
        };
        let Some(chunk) = next else {
            return Ok(bytes);
        };
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            return Err(GitHubRequestError::Ambiguous);
        }
        bytes.extend_from_slice(&chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_request_head(stream: &mut tokio::net::TcpStream) {
        let mut buf = [0u8; 1024];
        let mut total = Vec::new();
        while !total.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            total.extend_from_slice(&buf[..n]);
        }
    }

    async fn spawn_fixed_body_server(body_len: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            read_request_head(&mut stream).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b' '; 64 * 1024];
            let mut remaining = body_len;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                if stream.write_all(&chunk[..n]).await.is_err() {
                    return;
                }
                remaining -= n;
            }
        });
        format!("http://{addr}/")
    }

    async fn spawn_chunked_body_server(body_len: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            read_request_head(&mut stream).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b' '; 64 * 1024];
            let mut remaining = body_len;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                let frame_head = format!("{n:x}\r\n");
                if stream.write_all(frame_head.as_bytes()).await.is_err()
                    || stream.write_all(&chunk[..n]).await.is_err()
                    || stream.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
                remaining -= n;
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn read_response_body_rejects_oversized_response_with_ambiguous() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let stop = CancellationToken::new();
        let over_limit = crate::result::MCP_MAX_RETAINED_DOCUMENT_BYTES + 1;

        let fixed_url = spawn_fixed_body_server(over_limit).await;
        let fixed_resp = client.get(&fixed_url).send().await.unwrap();
        assert!(matches!(
            read_response_body(fixed_resp, &stop).await,
            Err(GitHubRequestError::Ambiguous)
        ));

        let chunked_url = spawn_chunked_body_server(over_limit).await;
        let chunked_resp = client.get(&chunked_url).send().await.unwrap();
        assert!(matches!(
            read_response_body(chunked_resp, &stop).await,
            Err(GitHubRequestError::Ambiguous)
        ));

        let ok_url = spawn_fixed_body_server(2).await;
        let ok_resp = client.get(&ok_url).send().await.unwrap();
        assert_eq!(read_response_body(ok_resp, &stop).await.unwrap(), b"  ");

        let exact_limit = crate::result::MCP_MAX_RETAINED_DOCUMENT_BYTES;
        let exact_url = spawn_chunked_body_server(exact_limit).await;
        let exact_resp = client.get(&exact_url).send().await.unwrap();
        assert_eq!(
            read_response_body(exact_resp, &stop).await.unwrap().len(),
            exact_limit
        );

        // Cancellation while waiting for chunks returns Ambiguous.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hold_tx, hold_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            read_request_head(&mut stream).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await;
            let _ = hold_rx.await;
        });
        let slow_resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            read_response_body(slow_resp, &cancel).await,
            Err(GitHubRequestError::Ambiguous)
        ));
        let _ = hold_tx.send(());
    }
}
