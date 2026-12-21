//! Composes resource-provider requests with the shared owner-bound network.

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
};
use tofu_front_host::routes::colab::{
    ColabBody, ColabNetworkError, ColabReply, ColabRequest, ColabTransport,
};
use tofu_front_host::routes::gdrive::{
    GdriveBody, GdriveNetworkError, GdriveReply, GdriveRequest, GdriveTransport,
};
use tofu_front_host::routes::oauth_reachability::{
    OAuthEndpoint, OAuthProbeReply, OAuthProbeResult, OAuthReachability,
};
use tofu_front_host::routes::resource_endpoint_probe::{
    ModelCatalogProbe, ResourceEndpointNetworkError, ResourceEndpointProbe,
};
use tofu_front_host::routes::resources_hub::{
    CloudDriveHttpReply, CloudDriveHttpRequest, CloudDriveTransport,
};
use tofu_mcp::network::{native::NativeNetworkBinding, NetworkClient};
use tokio::runtime::Handle;

pub(crate) struct ResourceNetwork {
    config_dir: PathBuf,
    clients: Mutex<HashMap<u64, OwnerNetworkClients>>,
}

struct OwnerNetworkClients {
    resource: Arc<NetworkClient>,
    subscription: Arc<NetworkClient>,
}

impl ResourceNetwork {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn client(&self, owner: u64) -> Option<Arc<NetworkClient>> {
        self.owner_client(owner, |clients| Arc::clone(&clients.resource))
    }

    pub(crate) fn subscription_client(&self, owner: u64) -> Option<Arc<NetworkClient>> {
        self.owner_client(owner, |clients| Arc::clone(&clients.subscription))
    }

    fn owner_client(
        &self,
        owner: u64,
        select: impl FnOnce(&OwnerNetworkClients) -> Arc<NetworkClient>,
    ) -> Option<Arc<NetworkClient>> {
        let mut clients = self.clients.lock().ok()?;
        if let Some(client) = clients.get(&owner) {
            return Some(select(client));
        }
        let runtime = Handle::try_current().ok()?;
        let binding =
            NativeNetworkBinding::for_process(owner, self.config_dir.clone(), runtime, None)
                .ok()?;
        let pair = OwnerNetworkClients {
            resource: Arc::new(binding.exact_client(None)),
            subscription: Arc::new(binding.exact_client(Some("subscription".to_owned()))),
        };
        let client = select(&pair);
        clients.insert(owner, pair);
        Some(client)
    }
}

const GOOGLE_INTERACTIVE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn redacted_url_target(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(url) => format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap_or("unknown"),
            url.path()
        ),
        Err(_) => "<invalid-url>".to_owned(),
    }
}

impl ColabTransport for ResourceNetwork {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: ColabRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            let client = self.client(owner).ok_or_else(|| {
                eprintln!("[resource_network] colab client unavailable for owner={owner}");
                ColabNetworkError
            })?;
            let url = request.url.as_str();
            let method_label = match &request.body {
                ColabBody::Empty => "GET",
                ColabBody::Delete => "DELETE",
                ColabBody::Json(_) | ColabBody::Form(_) => "POST",
            };
            let target = redacted_url_target(url);
            let response = client
                .send(url, |client| {
                    let request = match &request.body {
                        ColabBody::Empty => client.get(url),
                        ColabBody::Delete => client.delete(url),
                        ColabBody::Json(body) => client.post(url).json(body),
                        ColabBody::Form(form) => client
                            .post(url)
                            .header("content-type", "application/x-www-form-urlencoded")
                            .body(form.clone()),
                    }
                    .timeout(GOOGLE_INTERACTIVE_REQUEST_TIMEOUT);
                    match bearer {
                        Some(bearer) => request.bearer_auth(bearer),
                        None => request,
                    }
                })
                .await
                .map_err(|err| {
                    eprintln!(
                        "[resource_network] colab {method_label} {target} failed (owner={owner}): {err}"
                    );
                    ColabNetworkError
                })?;
            let status = response.status();
            let body = match response.json().await {
                Ok(body) => body,
                Err(_) if !status.is_success() => serde_json::Value::Null,
                Err(err) => {
                    eprintln!(
                        "[resource_network] colab {method_label} {target} status={} decode failed: {err}",
                        status.as_u16()
                    );
                    return Err(ColabNetworkError);
                }
            };
            Ok(ColabReply { status, body })
        })
    }
}

const GDRIVE_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

impl GdriveTransport for ResourceNetwork {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: GdriveRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<GdriveReply, GdriveNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            let client = self.client(owner).ok_or_else(|| {
                eprintln!("[resource_network] gdrive client unavailable for owner={owner}");
                GdriveNetworkError
            })?;
            let url = request.url.as_str();
            let method = request.method.clone();
            let target = redacted_url_target(url);
            let req_timeout = if matches!(request.body, GdriveBody::Raw { .. })
                || url.contains("alt=media")
                || url.contains("/export")
            {
                tofu_mcp::network::MCP_DEFAULT_TIMEOUT
            } else {
                GOOGLE_INTERACTIVE_REQUEST_TIMEOUT
            };
            let mut response = client
                .send(url, |http| {
                    let mut builder = http.request(method.clone(), url).timeout(req_timeout);
                    builder = match &request.body {
                        GdriveBody::Empty => builder,
                        GdriveBody::Form(form) => builder
                            .header("content-type", "application/x-www-form-urlencoded")
                            .body(form.clone()),
                        GdriveBody::Json(val) => builder.json(val),
                        GdriveBody::Raw {
                            content_type,
                            bytes,
                        } => builder
                            .header("content-type", content_type.as_str())
                            .body(bytes.clone()),
                    };
                    match bearer {
                        Some(tok) => builder.bearer_auth(tok),
                        None => builder,
                    }
                })
                .await
                .map_err(|err| {
                    eprintln!(
                        "[resource_network] gdrive {method} {target} failed (owner={owner}): {err}"
                    );
                    GdriveNetworkError
                })?;
            let status = response.status();
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|err| {
                eprintln!(
                    "[resource_network] gdrive {method} {target} read failed (owner={owner}): {err}"
                );
                GdriveNetworkError
            })? {
                if bytes.len().saturating_add(chunk.len()) > GDRIVE_MAX_RESPONSE_BYTES {
                    bytes.extend_from_slice(&chunk[..GDRIVE_MAX_RESPONSE_BYTES - bytes.len()]);
                    break;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(GdriveReply { status, bytes })
        })
    }
}

impl CloudDriveTransport for ResourceNetwork {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: CloudDriveHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<CloudDriveHttpReply, String>> + Send + 'a>> {
        Box::pin(async move {
            let client = self
                .client(owner)
                .ok_or_else(|| "Owner network client unavailable".to_owned())?;
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|_| format!("Invalid HTTP method '{}'", request.method))?;
            let url = request.url.as_str();
            let req_headers = request.headers;
            let req_body = request.body;
            let mut response = client
                .send(url, |http| {
                    let mut builder = http.request(method.clone(), url);
                    for (k, v) in &req_headers {
                        builder = builder.header(k.as_str(), v.as_str());
                    }
                    if !req_body.is_empty() {
                        builder = builder.body(req_body.clone());
                    }
                    builder
                })
                .await
                .map_err(|e| format!("Network request failed: {e}"))?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_owned(), val.to_owned()))
                })
                .collect();
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("Failed reading response stream: {e}"))?
            {
                if body.len().saturating_add(chunk.len()) > GDRIVE_MAX_RESPONSE_BYTES {
                    body.extend_from_slice(&chunk[..GDRIVE_MAX_RESPONSE_BYTES - body.len()]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(CloudDriveHttpReply {
                status,
                headers,
                body,
            })
        })
    }
}

const OAUTH_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const OAUTH_PROBE_RESPONSE_LIMIT: usize = 64 * 1024;

impl OAuthReachability for ResourceNetwork {
    fn probe(&self, owner: u64, endpoint: OAuthEndpoint) -> OAuthProbeResult<'_> {
        Box::pin(async move {
            let client = self.subscription_client(owner)?;
            let url = endpoint.url();
            let mut reply = client
                .send(url, |client| client.get(url).timeout(OAUTH_PROBE_TIMEOUT))
                .await
                .ok()?;
            let status = reply.status().as_u16();
            let location = reply
                .headers()
                .get(http::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut body = Vec::new();
            while let Some(chunk) = reply.chunk().await.ok()? {
                if body.len().saturating_add(chunk.len()) > OAUTH_PROBE_RESPONSE_LIMIT {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            Some(OAuthProbeReply {
                status,
                location,
                body,
            })
        })
    }
}

impl ResourceEndpointProbe for ResourceNetwork {
    fn status<'a>(
        &'a self,
        owner: u64,
        url: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<http::StatusCode, ResourceEndpointNetworkError>> + Send + 'a,
        >,
    > {
        Box::pin(async move {
            let client = self.client(owner).ok_or(ResourceEndpointNetworkError)?;
            // Exact routing returns redirect responses and carries no service credential.
            client
                .send(url, |client| client.get(url))
                .await
                .map(|reply| reply.status())
                .map_err(|_| ResourceEndpointNetworkError)
        })
    }

    fn has_model<'a>(
        &'a self,
        probe: ModelCatalogProbe<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ResourceEndpointNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            let client = self
                .client(probe.owner)
                .ok_or(ResourceEndpointNetworkError)?;
            let response = client
                .send(probe.url, |client| {
                    let mut request = client.get(probe.url);
                    for (name, value) in probe.headers {
                        request = request.header(name, value);
                    }
                    if let Some(key) = probe.bearer {
                        request = request.bearer_auth(key);
                    }
                    request
                })
                .await
                .map_err(|_| ResourceEndpointNetworkError)?;
            if !response.status().is_success() {
                return Ok(false);
            }
            let catalog: serde_json::Value = response
                .json()
                .await
                .map_err(|_| ResourceEndpointNetworkError)?;
            Ok(catalog["data"].as_array().is_some_and(|models| {
                models
                    .iter()
                    .filter_map(|model| model["id"].as_str())
                    .any(|id| probe.wire_models.contains(&id))
            }))
        })
    }
}
